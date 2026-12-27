// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! A [`Cache`](crate::Cache) backed by the Redis master named in Sentinel.
//!
//! Construct with the master's name and one or more Sentinel URLs, e.g.
//! `RedisSentinelCache::new("mymaster", &["redis://127.0.0.1:26379"], 16)`.
//! Sentinel resolves the master whenever the pool creates a connection, so a
//! lost connection is replaced through the Sentinels on the next checkout.
//!
//! Existing pooled connections are not role-checked: `deadpool-redis` only
//! `PING`s a connection on recycle. After a failover, a demoted master that is
//! still reachable as a replica can therefore keep serving stale connections —
//! reads may succeed and writes fail with `READONLY`. If the old master stays
//! up, rebuild the cache (or drain the pool) after the failover.
//!
//! ACL credentials in the Sentinel URLs (`redis://user:pass@host:26379`)
//! authenticate the Sentinel nodes; `rediss://` (with `redis-tls`) selects TLS
//! to them. The first Sentinel URL also supplies the master connection's ACL
//! credentials, database, protocol, and TLS mode through
//! `SentinelNodeConnectionInfo`, so an ACL-protected or TLS-only master works
//! when its Sentinel URLs carry the same settings.

use std::time::Duration;

use async_trait::async_trait;

use crate::CacheError;
use crate::redis_cache::{RedisOptions, RedisPoolStatus, conn_err, to_pool_status};
use crate::redis_ha::{HaCacheBackend, impl_cache_for_ha};

/// A [`Cache`](crate::Cache) backed by a pool of connections to the current
/// Sentinel master.
///
/// Every command's reply is bounded at the configured response timeout (30
/// seconds by default); a checkout waiting on an exhausted pool has its own
/// fixed 30-second wait. Both fail with [`CacheError::ConnectionError`].
pub struct RedisSentinelCache {
    backend: SentinelBackend,
}

struct SentinelBackend {
    pool: deadpool_redis::sentinel::Pool,
    response_timeout: Duration,
}

#[async_trait]
impl HaCacheBackend for SentinelBackend {
    type Conn = deadpool_redis::sentinel::Connection;

    async fn checkout(&self) -> Result<Self::Conn, CacheError> {
        let mut conn = self.pool.get().await.map_err(conn_err)?;
        conn.set_response_timeout(self.response_timeout);
        Ok(conn)
    }

    fn status(&self) -> deadpool_redis::Status {
        self.pool.status()
    }
}

impl RedisSentinelCache {
    /// Create a cache for `master_name`, discovering it through `sentinels`
    /// (e.g. `["redis://127.0.0.1:26379"]`) with a pool of at most `max_size`
    /// connections and [`RedisOptions::default`] otherwise.
    ///
    /// Connects eagerly: an unreachable Sentinel or master fails here rather
    /// than on the first command.
    pub async fn new(
        master_name: &str,
        sentinels: &[&str],
        max_size: usize,
    ) -> Result<Self, CacheError> {
        Self::with_options(
            master_name,
            sentinels,
            RedisOptions { max_size, ..RedisOptions::default() },
        )
        .await
    }

    /// Create a cache with explicit [`RedisOptions`]. `response_timeout` bounds
    /// every command on the sentinel-master connection.
    ///
    /// Connects eagerly, like [`RedisSentinelCache::new`].
    pub async fn with_options(
        master_name: &str,
        sentinels: &[&str],
        options: RedisOptions,
    ) -> Result<Self, CacheError> {
        let pool = crate::shared::redis::sentinel::build_pool(
            master_name,
            sentinels,
            options.max_size,
            options.response_timeout,
        )
        .await
        .map_err(CacheError::ConnectionError)?;
        Ok(Self { backend: SentinelBackend { pool, response_timeout: options.response_timeout } })
    }

    /// Current pool metrics: `max_size`, open `size`, idle `available`
    /// connections, and futures `waiting` for one. A snapshot, not a
    /// consistent view under load.
    pub fn status(&self) -> deadpool_redis::Status {
        self.backend.status()
    }

    /// A crate-owned snapshot of the pool: `max_size`, open `size`, and idle
    /// `available` connections.
    pub fn pool_status(&self) -> RedisPoolStatus {
        to_pool_status(self.status())
    }
}

impl_cache_for_ha!(RedisSentinelCache);

#[cfg(test)]
mod tests {
    use super::*;
    use deadpool_redis::Runtime;
    use deadpool_redis::sentinel::{Config, SentinelServerType};

    fn config() -> Config {
        Config::from_urls(
            vec!["redis://127.0.0.1:26379".to_string()],
            "mymaster".to_string(),
            SentinelServerType::Master,
        )
    }

    #[test]
    fn config_keeps_the_master_name_and_sentinel_urls() {
        let config = config();
        assert_eq!(config.master_name, "mymaster");
        assert_eq!(config.urls.as_deref(), Some(&["redis://127.0.0.1:26379".to_string()][..]));
    }

    #[test]
    fn pool_status_reports_the_configured_size_before_any_connection() {
        let pool =
            config().builder().unwrap().max_size(3).runtime(Runtime::Tokio1).build().unwrap();
        let cache = RedisSentinelCache {
            backend: SentinelBackend { pool, response_timeout: Duration::from_secs(1) },
        };
        let status = cache.pool_status();
        assert_eq!(status.max_size, 3);
        assert_eq!(status.size, 0);
        assert_eq!(status.available, 0);
    }

    #[tokio::test]
    async fn an_empty_sentinel_list_is_a_connection_error() {
        match RedisSentinelCache::new("mymaster", &[], 1).await {
            Err(CacheError::ConnectionError(_)) => {}
            Err(other) => panic!("expected a connection error, got {other:?}"),
            Ok(_) => panic!("an empty sentinel list must not build"),
        }
    }
}
