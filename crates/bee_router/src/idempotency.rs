// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! Opt-in idempotency/replay middleware for non-`GET`/`HEAD` requests.
//!
//! Enable it on a [`Router`](crate::Router) with
//! [`Router::idempotency`](crate::Router::idempotency). A request carrying an
//! `Idempotency-Key` header is hashed with its method, path/query, `Host`
//! authority, `Authorization`, `Cookie`, `Accept`, `Content-Type`, request
//! body, and the key itself into an opaque cache key under `bee:idem:`. On a
//! cache hit the stored response is replayed with `X-Bee-Idempotency:
//! replayed`; on a miss the handler runs once and an eligible `2xx` response is
//! stored before it is returned.
//!
//! Request identity and limits:
//! - Keys are validated at the boundary: 1..=128 ASCII alphanumerics or `-_.`.
//!   Invalid keys return `400` without running the handler.
//! - The request body of a keyed non-`GET`/`HEAD` request is buffered so it
//!   can be hashed (up to [`IdempotencyConfig::max_request_body`], default
//!   2 MiB) and then handed unchanged to the handler. Bodies that exceed the
//!   limit or fail to read return `413` with `X-Bee-Idempotency: body-too-large`
//!   without running the handler.
//! - Responses are cached only when the status is `2xx`, the exact body size
//!   is at most [`IdempotencyConfig::max_body`] (default 1 MiB), there is no
//!   `Set-Cookie` or `Vary` header, and `Cache-Control` does not contain a
//!   `no-store`, `private`, or `no-cache` directive (parsed comma-separated,
//!   case-insensitively). Otherwise the response passes through untouched.
//! - Before storing, hop-by-hop headers (`connection`, `keep-alive`,
//!   `proxy-authenticate`, `proxy-authorization`, `te`, `trailer`,
//!   `transfer-encoding`, `upgrade`), `content-length`, `date`, and `age` are
//!   stripped. Replay rebuilds the body from stored bytes, preserves the
//!   remaining headers, and lets the server set length; no other headers are
//!   filtered or rewritten.
//!
//! Concurrency and failure handling:
//! - A process-local single-flight guard keyed by the hashed cache key is
//!   acquired **before** the cache lookup. Duplicate requests for a key that is
//!   already executing return `409` with `X-Bee-Idempotency: in-progress`; a
//!   request that finds a stored entry while holding the guard replays it.
//!   The RAII guard is released on completion, panic unwind, or future drop.
//!   Cross-process duplicates are not guarded: two instances sharing a cache
//!   can both execute the same key, so use a shared lock (or route by key)
//!   when running more than one instance.
//! - Cache reads/writes are each bounded by [`IdempotencyConfig::cache_timeout`]
//!   (default 2 s). A read timeout or error is treated as a miss; a write
//!   timeout or error skips caching. The middleware itself runs inside the
//!   router's 30 s timeout, which also bounds body buffering and the handler.
//!
//! The stored format is private to this module: magic `BID1`, status `u16` BE,
//! header count `u16` BE, then per header a `u16` BE length-prefixed name and a
//! `u32` BE length-prefixed value, followed by the raw body. Decode validates
//! every length against the payload before allocating, rejects `Set-Cookie`,
//! `Vary`, and stripped headers, and treats any malformed entry as a miss.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, HttpBody, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::{
    ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, COOKIE, HOST, SET_COOKIE, VARY,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use bee_cache::Cache;
use tokio::time::timeout;

const KEY_PREFIX: &str = "bee:idem:";
const MAGIC: &[u8; 4] = b"BID1";
const KEY_HEADER: &str = "idempotency-key";
const MARKER_HEADER: &str = "x-bee-idempotency";
const DEFAULT_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const DEFAULT_MAX_BODY: usize = 1024 * 1024;
const DEFAULT_MAX_REQUEST_BODY: usize = 2 * 1024 * 1024;
const DEFAULT_CACHE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_KEY_LEN: usize = 128;
const MAX_HEADERS: usize = 128;
const MAX_HEADER_NAME: usize = 256;
const MAX_HEADER_VALUE: usize = 16 * 1024;

/// Configuration for [`Router::idempotency`](crate::Router::idempotency).
#[derive(Clone)]
pub struct IdempotencyConfig {
    cache: Arc<dyn Cache>,
    ttl: Duration,
    max_body: usize,
    max_request_body: usize,
    cache_timeout: Duration,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl IdempotencyConfig {
    /// Replay stored responses from `cache`. TTL defaults to 24 hours, the
    /// maximum cached response body to 1 MiB, the maximum buffered request
    /// body to 2 MiB, and cache I/O timeout to 2 seconds.
    pub fn new(cache: Arc<dyn Cache>) -> Self {
        Self {
            cache,
            ttl: DEFAULT_TTL,
            max_body: DEFAULT_MAX_BODY,
            max_request_body: DEFAULT_MAX_REQUEST_BODY,
            cache_timeout: DEFAULT_CACHE_TIMEOUT,
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// How long a stored response may be replayed. The `Cache` trait stores
    /// whole seconds; panics below one second.
    pub fn ttl(mut self, ttl: Duration) -> Self {
        assert!(ttl >= Duration::from_secs(1), "cache TTL must be at least 1s");
        self.ttl = ttl;
        self
    }

    /// Maximum exact response body size that may be stored. Unknown-length,
    /// streaming, and larger bodies pass through without caching.
    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = bytes;
        self
    }

    /// Maximum request body size buffered to hash it for keyed non-`GET`/
    /// `HEAD` requests. Larger or unreadable bodies get `413` without running
    /// the handler. Defaults to 2 MiB.
    pub fn max_request_body(mut self, bytes: usize) -> Self {
        self.max_request_body = bytes;
        self
    }

    /// Maximum time one cache read or write may take. A slow read is treated
    /// as a miss and a slow write skips caching. Defaults to 2 seconds; panics
    /// when zero.
    pub fn cache_timeout(mut self, timeout: Duration) -> Self {
        assert!(!timeout.is_zero(), "cache timeout must be nonzero");
        self.cache_timeout = timeout;
        self
    }
}

/// RAII entry in the process-local in-flight set. Dropping removes the key on
/// normal return, panic unwind, and future cancellation alike.
struct InFlightGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl InFlightGuard {
    fn acquire(in_flight: &Arc<Mutex<HashSet<String>>>, key: &str) -> Option<Self> {
        let mut set = in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if !set.insert(key.to_owned()) {
            return None;
        }
        Some(Self { in_flight: Arc::clone(in_flight), key: key.to_owned() })
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut set = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.key);
    }
}

/// axum middleware installed by [`Router::idempotency`](crate::Router::idempotency).
pub(crate) async fn middleware(
    State(config): State<IdempotencyConfig>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(request.method(), &Method::GET | &Method::HEAD) {
        return next.run(request).await;
    }
    let Some(raw_key) = request.headers().get(KEY_HEADER) else {
        return next.run(request).await;
    };
    let key = match raw_key.to_str() {
        Ok(key) if valid_key(key) => key.to_owned(),
        _ => return bad_request(),
    };

    // The request body is part of the idempotency identity, so buffer it
    // before hashing; the handler receives the same bytes.
    let (parts, body) = request.into_parts();
    let request_body = match to_bytes(body, config.max_request_body).await {
        Ok(bytes) => bytes,
        Err(_) => return payload_too_large(),
    };
    let cache_key = cache_key(&parts, &key, &request_body);
    let request = Request::from_parts(parts, Body::from(request_body));

    // Acquire before the cache lookup so a concurrent request that saw a miss
    // cannot re-run the handler after the first one releases the guard.
    let Some(guard) = InFlightGuard::acquire(&config.in_flight, &cache_key) else {
        return in_progress();
    };

    // Cache read failures, timeouts, and corrupt entries degrade to a normal
    // execution.
    let cached = timeout(config.cache_timeout, config.cache.get(&cache_key)).await;
    if let Ok(Ok(Some(bytes))) = cached
        && let Some(entry) = decode(&bytes, config.max_body)
    {
        return entry.replay();
    }

    let response = next.run(request).await;
    if !response.status().is_success()
        || response.headers().contains_key(SET_COOKIE)
        || response.headers().contains_key(VARY)
        || cache_control_forbids(response.headers())
    {
        return response;
    }
    let Some(size) = response.body().size_hint().exact() else {
        return response;
    };
    if size > config.max_body as u64 {
        return response;
    }

    let (parts, body) = response.into_parts();
    let bytes = match to_bytes(body, config.max_body).await {
        Ok(bytes) => bytes,
        // The body was consumed while buffering, so it cannot be passed
        // through unchanged; report the read failure without caching.
        Err(_) => return internal_error(),
    };
    if let Some(encoded) = encode(parts.status, &parts.headers, &bytes) {
        let ttl_secs = config.ttl.as_secs().max(1);
        // A write timeout or error skips caching; the response still returns.
        let _ =
            timeout(config.cache_timeout, config.cache.set(&cache_key, encoded, Some(ttl_secs)))
                .await;
    }
    drop(guard);
    Response::from_parts(parts, Body::from(bytes))
}

fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_LEN
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Stable, opaque 128-bit key from method, path/query, host authority,
/// `Authorization`, `Cookie`, the idempotency key, and the request body.
/// Hashing keeps user keys, credentials, and query strings out of shared cache
/// keys and isolates tenants/representations.
fn cache_key(parts: &Parts, key: &str, body: &[u8]) -> String {
    let mut first = 0xcbf2_9ce4_8422_2325_u64;
    let mut second = 0x9e37_79b9_7f4a_7c15_u64;
    let path = parts.uri.path_and_query().map(|path| path.as_str()).unwrap_or_default();
    let authority = parts
        .headers
        .get(HOST)
        .map(HeaderValue::as_bytes)
        .or_else(|| parts.uri.authority().map(|authority| authority.as_str().as_bytes()))
        .unwrap_or_default();

    hash_field(&mut first, &mut second, parts.method.as_str().as_bytes());
    hash_field(&mut first, &mut second, path.as_bytes());
    hash_field(&mut first, &mut second, authority);
    for header in [AUTHORIZATION, COOKIE, ACCEPT, CONTENT_TYPE] {
        let values = parts.headers.get_all(header);
        hash_field(&mut first, &mut second, &(values.iter().count() as u64).to_le_bytes());
        for value in values.iter() {
            hash_field(&mut first, &mut second, value.as_bytes());
        }
    }
    hash_field(&mut first, &mut second, key.as_bytes());
    hash_field(&mut first, &mut second, body);
    format!("{KEY_PREFIX}{first:016x}{second:016x}")
}

fn hash_field(first: &mut u64, second: &mut u64, bytes: &[u8]) {
    // Length-prefix each field so concatenation cannot alias.
    let len = (bytes.len() as u64).to_le_bytes();
    *first = mix(*first, &len, 0x0000_0100_0000_01b3);
    *first = mix(*first, bytes, 0x0000_0100_0000_01b3);
    *second = mix(*second, &len, 0xff51_afd7_ed55_8ccd);
    *second = mix(*second, bytes, 0xff51_afd7_ed55_8ccd);
}

fn mix(mut hash: u64, bytes: &[u8], prime: u64) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(prime);
    }
    hash
}

struct Entry {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Entry {
    fn replay(self) -> Response {
        let mut response = Response::new(Body::from(self.body));
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers;
        response
            .headers_mut()
            .insert(HeaderName::from_static(MARKER_HEADER), HeaderValue::from_static("replayed"));
        response
    }
}

/// Response `Cache-Control` forbids caching when any comma-separated directive
/// is `no-store`, `private`, or `no-cache` (case-insensitive, optional value).
fn cache_control_forbids(headers: &HeaderMap) -> bool {
    headers.get_all(CACHE_CONTROL).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value.split(',').any(|directive| {
                let name = directive.split('=').next().unwrap_or_default().trim();
                name.eq_ignore_ascii_case("no-store")
                    || name.eq_ignore_ascii_case("private")
                    || name.eq_ignore_ascii_case("no-cache")
            })
        })
    })
}

/// Hop-by-hop headers plus framing/date/age headers are not replayed; the
/// server recomputes length and date for the replayed body.
fn skip_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "date"
            | "age"
    )
}

/// Encode a response; `None` when the header set exceeds the entry limits.
fn encode(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> Option<Vec<u8>> {
    let kept: Vec<(&HeaderName, &HeaderValue)> =
        headers.iter().filter(|(name, _)| !skip_header(name)).collect();
    if kept.len() > MAX_HEADERS {
        return None;
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&status.as_u16().to_be_bytes());
    out.extend_from_slice(&(kept.len() as u16).to_be_bytes());
    for (name, value) in kept {
        let name = name.as_str().as_bytes();
        let value = value.as_bytes();
        if name.len() > MAX_HEADER_NAME || value.len() > MAX_HEADER_VALUE {
            return None;
        }
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name);
        out.extend_from_slice(&(value.len() as u32).to_be_bytes());
        out.extend_from_slice(value);
    }
    out.extend_from_slice(body);
    Some(out)
}

/// Decode a cache value. Any malformed entry is a miss; it must never turn
/// into an error for the request.
fn decode(bytes: &[u8], max_body: usize) -> Option<Entry> {
    if bytes.len() < 4 + 2 + 2 {
        return None;
    }
    let mut cursor = 0;
    let take = |cursor: &mut usize, len: usize| -> Option<&[u8]> {
        let end = cursor.checked_add(len)?;
        let slice = bytes.get(*cursor..end)?;
        *cursor = end;
        Some(slice)
    };
    if take(&mut cursor, 4)? != MAGIC {
        return None;
    }
    let status =
        StatusCode::from_u16(u16::from_be_bytes(take(&mut cursor, 2)?.try_into().ok()?)).ok()?;
    if !status.is_success() {
        return None;
    }
    let count = u16::from_be_bytes(take(&mut cursor, 2)?.try_into().ok()?) as usize;
    if count > MAX_HEADERS {
        return None;
    }
    let mut headers = HeaderMap::with_capacity(count);
    for _ in 0..count {
        let name_len = u16::from_be_bytes(take(&mut cursor, 2)?.try_into().ok()?) as usize;
        if name_len == 0 || name_len > MAX_HEADER_NAME {
            return None;
        }
        let name = HeaderName::from_bytes(take(&mut cursor, name_len)?).ok()?;
        if skip_header(&name) || name == SET_COOKIE || name == VARY {
            return None;
        }
        let value_len = u32::from_be_bytes(take(&mut cursor, 4)?.try_into().ok()?) as usize;
        if value_len > MAX_HEADER_VALUE {
            return None;
        }
        let value = HeaderValue::from_bytes(take(&mut cursor, value_len)?).ok()?;
        headers.append(name, value);
    }
    let body_len = bytes.len() - cursor;
    if body_len > max_body {
        return None;
    }
    let body = take(&mut cursor, body_len)?.to_vec();
    Some(Entry { status, headers, body })
}

fn bad_request() -> Response {
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("invalid Idempotency-Key"))
        .expect("static response is valid")
}

fn payload_too_large() -> Response {
    Response::builder()
        .status(StatusCode::PAYLOAD_TOO_LARGE)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(MARKER_HEADER, "body-too-large")
        .body(Body::from("request body too large or unreadable"))
        .expect("static response is valid")
}

fn in_progress() -> Response {
    Response::builder()
        .status(StatusCode::CONFLICT)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(MARKER_HEADER, "in-progress")
        .body(Body::from("request with this Idempotency-Key is already in progress"))
        .expect("static response is valid")
}

fn internal_error() -> Response {
    Response::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("response body could not be buffered"))
        .expect("static response is valid")
}

#[cfg(test)]
mod tests;
