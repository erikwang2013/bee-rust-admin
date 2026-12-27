// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! A [`Cache`] backed by a memcached server.
//!
//! `memcache` 0.17 is synchronous — there is no async client to use — so every
//! operation runs on a blocking thread ([`tokio::task::spawn_blocking`])
//! against a shared `Arc<Client>`. Blocking because the client is safe to
//! share: it ships its own connection pool (`Client::with_pool_size`, default
//! size 4), so the pool bounds the sockets and operations beyond the pool size
//! wait for a checkout (r2d2's 30 s default timeout) rather than opening more.
//!
//! Counter semantics are memcached's, not Redis's, and [`Cache::incr`]
//! compensates where the trait promises otherwise: a missing counter is
//! created at 0 *without* the delta being applied (see `create_counter`), and
//! counters are unsigned, so nothing here can go negative.
//!
//! This deliberately duplicates `bee_kv::MemcacheStore`'s connection handling
//! rather than sharing it: the two traits disagree on the value type
//! (`Vec<u8>` here, `String` there), and one small copy beats an internal crate
//! or a lossy adapter.

use std::sync::Arc;

use async_trait::async_trait;
use memcache::{Client, CommandError, MemcacheError};

use crate::shared::memcache::{NON_NUMERIC_COUNTER, create_counter, normalize, wire_expiration};
use crate::{Cache, CacheError};

/// A [`Cache`] backed by a memcached server.
pub struct MemcacheCache {
    client: Arc<Client>,
}

impl MemcacheCache {
    /// Connect to `addr` — `"host:port"` (scheme added when missing) — with the
    /// client's default pool size (4).
    ///
    /// Connects eagerly (the pool opens its sockets here), so a bad address or
    /// an unreachable server fails in the constructor. Not an `async fn`: the
    /// client is synchronous, and only the operations run on blocking threads.
    pub fn new(addr: &str) -> Result<Self, CacheError> {
        Self::with_pool_size(addr, 4)
    }

    /// Connect with an explicit pool size — see [`MemcacheCache`] for what the
    /// limit means for concurrent operations.
    pub fn with_pool_size(addr: &str, size: u32) -> Result<Self, CacheError> {
        let client = Client::with_pool_size(normalize(addr), size)
            .map_err(|e| CacheError::ConnectionError(format!("failed to connect: {e}")))?;
        Ok(Self { client: Arc::new(client) })
    }

    /// Run one synchronous client operation on a blocking thread. The pool
    /// lives behind the `Arc`, so the closure gets the shared client; the
    /// borrow ends with the task, hence `'static`.
    async fn blocking<T, F>(&self, op: F) -> Result<T, CacheError>
    where
        T: Send + 'static,
        F: FnOnce(&Client) -> Result<T, MemcacheError> + Send + 'static,
    {
        let client = Arc::clone(&self.client);
        tokio::task::spawn_blocking(move || op(&client))
            .await
            .map_err(|e| CacheError::ConnectionError(format!("blocking task failed: {e}")))?
            .map_err(map_err)
    }
}

#[async_trait]
impl Cache for MemcacheCache {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, CacheError> {
        let key = key.to_string();
        // `Vec<u8>` converts byte-for-byte (the crate special-cases it), so any
        // blob survives the trip.
        self.blocking(move |c| c.get::<Vec<u8>>(&key)).await
    }

    async fn set(&self, key: &str, value: Vec<u8>, ttl: Option<u64>) -> Result<(), CacheError> {
        let key = key.to_string();
        match ttl {
            // No TTL: memcached's 0 means *never expires*.
            None => self.blocking(move |c| c.set(key.as_str(), value.as_slice(), 0)).await,
            // A zero TTL means already expired = absent, which is not something
            // the protocol can express (`0` is the opposite); deleting is the
            // only way, and a missing key is not an error here.
            Some(0) => self.blocking(move |c| c.delete(&key).map(|_| ())).await,
            Some(seconds) => {
                let expiration = wire_expiration(seconds);
                self.blocking(move |c| c.set(key.as_str(), value.as_slice(), expiration)).await
            }
        }
    }

    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        let key = key.to_string();
        match self.blocking(move |c| c.delete(&key)).await? {
            true => Ok(()),
            false => Err(CacheError::NotFound),
        }
    }

    async fn incr(&self, key: &str) -> Result<i64, CacheError> {
        let key = key.to_string();
        self.blocking(move |c| {
            create_counter(c, &key)?;
            Ok(c.increment(&key, 1)? as i64)
        })
        .await
    }
}

/// A server-side refusal of the *stored data* — `increment` on a non-numeric
/// value — is not a connection problem; everything else is. (The binary
/// protocol reports that refusal as a status code, the text one as a
/// `CLIENT_ERROR`, hence the two shapes.)
fn map_err(e: MemcacheError) -> CacheError {
    let message = e.to_string();
    match e {
        MemcacheError::CommandError(CommandError::Unknown(code)) if code == NON_NUMERIC_COUNTER => {
            CacheError::SerializeError(message)
        }
        MemcacheError::ClientError(_) => CacheError::SerializeError(message),
        _ => CacheError::ConnectionError(message),
    }
}
