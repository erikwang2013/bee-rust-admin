// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
use super::*;
use axum::http::header::{CACHE_CONTROL, CONNECTION, DATE, SET_COOKIE, VARY};

fn key_for(method: Method, uri: &str, headers: &[(&str, &str)], key: &str, body: &[u8]) -> String {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let (parts, _) = builder.body(Body::empty()).unwrap().into_parts();
    cache_key(&parts, key, body)
}

fn entry_with_header(name: &str, value: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&200u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(name.len() as u16).to_be_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&(value.len() as u32).to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    out
}

#[test]
fn validates_key_charset_and_length() {
    assert!(valid_key("a"));
    assert!(valid_key("abc-123_.XYZ"));
    assert!(valid_key(&"x".repeat(MAX_KEY_LEN)));
    assert!(!valid_key(""));
    assert!(!valid_key("has space"));
    assert!(!valid_key("has/slash"));
    assert!(!valid_key("n\u{00e4}me"));
    assert!(!valid_key(&"x".repeat(MAX_KEY_LEN + 1)));
}

#[test]
fn cache_key_is_stable_opaque_and_scoped() {
    let base = key_for(Method::POST, "/a?x=1", &[("host", "example.com")], "raw-secret", b"body");
    assert!(base.starts_with(KEY_PREFIX));
    assert_eq!(base.len(), KEY_PREFIX.len() + 32);
    assert!(!base.contains("raw-secret"));
    assert!(!base.contains("/a"));
    assert_eq!(
        base,
        key_for(Method::POST, "/a?x=1", &[("host", "example.com")], "raw-secret", b"body")
    );

    let variants = [
        key_for(Method::POST, "/a?x=2", &[("host", "example.com")], "raw-secret", b"body"),
        key_for(Method::PUT, "/a?x=1", &[("host", "example.com")], "raw-secret", b"body"),
        key_for(Method::POST, "/a?x=1", &[("host", "other.com")], "raw-secret", b"body"),
        key_for(Method::POST, "/a?x=1", &[("host", "example.com")], "other-secret", b"body"),
        key_for(Method::POST, "/a?x=1", &[("host", "example.com")], "raw-secret", b"other"),
        key_for(
            Method::POST,
            "/a?x=1",
            &[("host", "example.com"), ("authorization", "Bearer a")],
            "raw-secret",
            b"body",
        ),
        key_for(
            Method::POST,
            "/a?x=1",
            &[("host", "example.com"), ("cookie", "s=1")],
            "raw-secret",
            b"body",
        ),
        key_for(
            Method::POST,
            "/a?x=1",
            &[("host", "example.com"), ("accept", "application/json")],
            "raw-secret",
            b"body",
        ),
        key_for(
            Method::POST,
            "/a?x=1",
            &[("host", "example.com"), ("content-type", "application/json")],
            "raw-secret",
            b"body",
        ),
    ];
    for variant in &variants {
        assert_ne!(&base, variant);
    }
    // Different Authorization/Accept/Content-Type values must not alias, and
    // repeated headers are counted.
    let auth_a = key_for(Method::POST, "/a", &[("authorization", "Bearer a")], "k", b"");
    let auth_b = key_for(Method::POST, "/a", &[("authorization", "Bearer b")], "k", b"");
    assert_ne!(auth_a, auth_b);
    let accept_a = key_for(Method::POST, "/a", &[("accept", "application/json")], "k", b"");
    let accept_b = key_for(Method::POST, "/a", &[("accept", "text/plain")], "k", b"");
    let accept_twice = key_for(
        Method::POST,
        "/a",
        &[("accept", "application/json"), ("accept", "application/json")],
        "k",
        b"",
    );
    assert_ne!(accept_a, accept_b);
    assert_ne!(accept_a, accept_twice);
    let ct_a = key_for(Method::POST, "/a", &[("content-type", "application/json")], "k", b"");
    let ct_b = key_for(Method::POST, "/a", &[("content-type", "text/plain")], "k", b"");
    assert_ne!(ct_a, ct_b);
}

#[test]
fn cache_control_directives_are_detected() {
    let mut headers = HeaderMap::new();
    assert!(!cache_control_forbids(&headers));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("public, max-age=60"));
    assert!(!cache_control_forbids(&headers));
    for directive in [
        "no-store",
        "max-age=0, No-Store",
        "private",
        "public, PRIVATE=\"Set-Cookie\"",
        "no-cache",
        " max-age=0 , no-cache=\"foo\" ",
    ] {
        headers.insert(CACHE_CONTROL, HeaderValue::from_str(directive).unwrap());
        assert!(cache_control_forbids(&headers), "{directive}");
    }
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("max-age=60"));
    headers.append(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    assert!(cache_control_forbids(&headers));
}

#[test]
fn entry_roundtrip_strips_hop_by_hop_and_preserves_others() {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.append("x-multi", HeaderValue::from_static("one"));
    headers.append("x-multi", HeaderValue::from_static("two"));
    headers.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    headers.insert("content-length", HeaderValue::from_static("11"));
    headers.insert(DATE, HeaderValue::from_static("Mon, 01 Jan 2026 00:00:00 GMT"));
    headers.insert("age", HeaderValue::from_static("120"));
    headers.insert("transfer-encoding", HeaderValue::from_static("chunked"));

    let encoded = encode(StatusCode::CREATED, &headers, b"{\"ok\":true}").unwrap();
    let entry = decode(&encoded, DEFAULT_MAX_BODY).unwrap();
    assert_eq!(entry.status, StatusCode::CREATED);
    assert_eq!(entry.body, b"{\"ok\":true}");
    assert_eq!(entry.headers.get(CONTENT_TYPE).unwrap(), "application/json");
    assert_eq!(entry.headers.get_all("x-multi").iter().count(), 2);
    for stripped in
        [CONNECTION.as_str(), "content-length", DATE.as_str(), "age", "transfer-encoding"]
    {
        assert!(entry.headers.get(stripped).is_none(), "{stripped}");
    }

    let replayed = entry.replay();
    assert_eq!(replayed.status(), StatusCode::CREATED);
    assert_eq!(replayed.headers().get(MARKER_HEADER).unwrap(), "replayed");
    assert_eq!(replayed.headers().get(CONTENT_TYPE).unwrap(), "application/json");
    assert!(replayed.headers().get("content-length").is_none());
}

#[test]
fn malformed_entries_decode_to_none() {
    assert!(decode(b"", DEFAULT_MAX_BODY).is_none());
    assert!(decode(b"BID", DEFAULT_MAX_BODY).is_none());
    let valid = encode(StatusCode::OK, &HeaderMap::new(), b"ok").unwrap();
    // The 8-byte header is the minimum entry size; the body is the remaining
    // bytes, so only truncation inside the header is malformed.
    for cut in 0..8 {
        assert!(decode(&valid[..cut], DEFAULT_MAX_BODY).is_none(), "cut {cut}");
    }
    let mut wrong_magic = valid.clone();
    wrong_magic[0] = b'x';
    assert!(decode(&wrong_magic, DEFAULT_MAX_BODY).is_none());

    let mut non_success = valid.clone();
    non_success[4..6].copy_from_slice(&500u16.to_be_bytes());
    assert!(decode(&non_success, DEFAULT_MAX_BODY).is_none());

    let mut huge_count = valid.clone();
    huge_count[6..8].copy_from_slice(&u16::MAX.to_be_bytes());
    assert!(decode(&huge_count, DEFAULT_MAX_BODY).is_none());

    // Body exceeds the configured cap.
    assert!(decode(&valid, 1).is_none());

    // Header value length larger than the remaining payload.
    let mut bad_len = Vec::new();
    bad_len.extend_from_slice(MAGIC);
    bad_len.extend_from_slice(&200u16.to_be_bytes());
    bad_len.extend_from_slice(&1u16.to_be_bytes());
    bad_len.extend_from_slice(&1u16.to_be_bytes());
    bad_len.push(b'x');
    bad_len.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(decode(&bad_len, DEFAULT_MAX_BODY).is_none());

    // Stored hop-by-hop/Set-Cookie/Vary headers are treated as corrupt.
    for (name, value) in [
        (CONNECTION.as_str(), "close"),
        (SET_COOKIE.as_str(), "session=abc"),
        (VARY.as_str(), "accept"),
    ] {
        assert!(decode(&entry_with_header(name, value), DEFAULT_MAX_BODY).is_none(), "{name}");
    }
}

#[test]
fn config_defaults_and_builders() {
    let cache: Arc<dyn Cache> = Arc::new(bee_cache::MemoryCache::new());
    let config = IdempotencyConfig::new(cache);
    assert_eq!(config.ttl, DEFAULT_TTL);
    assert_eq!(config.max_body, DEFAULT_MAX_BODY);
    assert_eq!(config.max_request_body, DEFAULT_MAX_REQUEST_BODY);
    assert_eq!(config.cache_timeout, DEFAULT_CACHE_TIMEOUT);
    let config = config
        .ttl(Duration::from_secs(5))
        .max_body(128)
        .max_request_body(256)
        .cache_timeout(Duration::from_millis(250));
    assert_eq!(config.ttl, Duration::from_secs(5));
    assert_eq!(config.max_body, 128);
    assert_eq!(config.max_request_body, 256);
    assert_eq!(config.cache_timeout, Duration::from_millis(250));
}

#[test]
#[should_panic(expected = "at least 1s")]
fn ttl_below_one_second_panics() {
    let cache: Arc<dyn Cache> = Arc::new(bee_cache::MemoryCache::new());
    let _ = IdempotencyConfig::new(cache).ttl(Duration::from_millis(500));
}

#[test]
#[should_panic(expected = "nonzero")]
fn zero_cache_timeout_panics() {
    let cache: Arc<dyn Cache> = Arc::new(bee_cache::MemoryCache::new());
    let _ = IdempotencyConfig::new(cache).cache_timeout(Duration::ZERO);
}
