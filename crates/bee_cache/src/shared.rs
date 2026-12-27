// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! Connection-pool plumbing shared by `bee_cache` and `bee_kv`.
//!
//! Public only so `bee_kv` can reuse the Redis / Memcache connection setup;
//! not part of the stable API.

#[cfg(feature = "redis")]
pub mod redis {
    use std::time::Duration;

    use deadpool_redis::{Runtime, Timeouts};

    /// Default upper bound on one command's round trip, so a server that
    /// accepts TCP but never replies surfaces as an error instead of hanging
    /// the caller.
    pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

    /// Construction options for a Redis-backed store or cache.
    #[derive(Debug, Clone, Copy)]
    pub struct RedisOptions {
        /// Maximum pooled connections. Values below 1 are clamped to 1.
        pub max_size: usize,
        /// Upper bound on one command's round trip.
        pub response_timeout: Duration,
    }

    impl Default for RedisOptions {
        fn default() -> Self {
            Self { max_size: 16, response_timeout: RESPONSE_TIMEOUT }
        }
    }

    /// A snapshot of a Redis connection pool.
    ///
    /// Counts are copied from `deadpool_redis::Status`; they are not a
    /// consistent view under load.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct RedisPoolStatus {
        /// Maximum pooled connections.
        pub max_size: usize,
        /// Connections currently open.
        pub size: usize,
        /// Idle connections ready to be handed out.
        pub available: usize,
    }

    /// Copy the `deadpool` counters into [`RedisPoolStatus`].
    pub fn pool_status(status: deadpool_redis::Status) -> RedisPoolStatus {
        RedisPoolStatus {
            max_size: status.max_size,
            size: status.size,
            available: status.available,
        }
    }

    fn timeouts() -> Timeouts {
        Timeouts {
            wait: Some(Duration::from_secs(30)),
            create: Some(Duration::from_secs(5)),
            recycle: Some(Duration::from_secs(5)),
        }
    }

    /// Build a Redis pool for `addr` and prove it serves a command, so a bad
    /// address fails at construction. Errors are the driver's text, mapped to
    /// each crate's own error type by the caller.
    pub async fn build_pool(
        addr: &str,
        max_size: usize,
        response_timeout: Duration,
    ) -> Result<deadpool_redis::Pool, String> {
        let pool = deadpool_redis::Config::from_url(addr)
            .builder()
            .map_err(|e| e.to_string())?
            .max_size(max_size.max(1))
            .timeouts(timeouts())
            .runtime(Runtime::Tokio1)
            .build()
            .map_err(|e| e.to_string())?;
        let mut conn = pool.get().await.map_err(|e| e.to_string())?;
        conn.set_response_timeout(response_timeout);
        redis::cmd("PING").query_async::<String>(&mut conn).await.map_err(|e| e.to_string())?;
        Ok(pool)
    }

    #[cfg(feature = "redis-sentinel")]
    pub mod sentinel {
        use std::time::Duration;

        use deadpool_redis::Runtime;
        use deadpool_redis::sentinel::{
            Config, SentinelNodeConnectionInfo, SentinelServerType, TlsMode,
        };

        use super::timeouts;

        /// Build a Sentinel-backed pool and prove the master serves a command,
        /// so a bad URL or an unreachable master fails at construction.
        pub async fn build_pool(
            master_name: &str,
            sentinels: &[&str],
            max_size: usize,
            response_timeout: Duration,
        ) -> Result<deadpool_redis::sentinel::Pool, String> {
            let urls = sentinels.iter().map(|url| url.to_string()).collect::<Vec<_>>();
            let pool = Config::from_urls(urls, master_name.to_string(), SentinelServerType::Master)
                .with_node_connection_info(master_node_info(sentinels))
                .builder()
                .map_err(|e| e.to_string())?
                .max_size(max_size.max(1))
                .timeouts(timeouts())
                .runtime(Runtime::Tokio1)
                .build()
                .map_err(|e| e.to_string())?;
            let mut conn = pool.get().await.map_err(|e| e.to_string())?;
            conn.set_response_timeout(response_timeout);
            redis::cmd("PING").query_async::<String>(&mut conn).await.map_err(|e| e.to_string())?;
            Ok(pool)
        }

        /// Master connection settings lifted from the first Sentinel URL.
        /// `deadpool-redis` passes ACL credentials, database, protocol, and TLS
        /// to the resolved master only through `SentinelNodeConnectionInfo`.
        pub fn master_node_info(sentinels: &[&str]) -> Option<SentinelNodeConnectionInfo> {
            let info = sentinels.first()?.parse::<redis::ConnectionInfo>().ok()?;
            let tls_mode = match info.addr() {
                redis::ConnectionAddr::TcpTls { insecure, .. } => {
                    Some(if *insecure { TlsMode::Insecure } else { TlsMode::Secure })
                }
                _ => None,
            };
            Some(SentinelNodeConnectionInfo {
                tls_mode,
                redis_connection_info: Some(info.redis_settings().clone().into()),
            })
        }
    }

    #[cfg(feature = "redis-cluster")]
    pub mod cluster {
        use std::time::Duration;

        use deadpool_redis::Runtime;
        use deadpool_redis::cluster::Config;

        use super::timeouts;

        /// Build a cluster pool and prove a node serves a command, so a bad
        /// URL or an unreachable cluster fails at construction.
        pub async fn build_pool(
            urls: &[&str],
            max_size: usize,
        ) -> Result<deadpool_redis::cluster::Pool, String> {
            let urls = urls.iter().map(|url| url.to_string()).collect::<Vec<_>>();
            let pool = Config::from_urls(urls)
                .builder()
                .map_err(|e| e.to_string())?
                .max_size(max_size.max(1))
                .timeouts(timeouts())
                .runtime(Runtime::Tokio1)
                .build()
                .map_err(|e| e.to_string())?;
            let mut conn = pool.get().await.map_err(|e| e.to_string())?;
            // Cluster commands have no configurable response bound; keep the
            // eager construction probe from hanging forever on a node that
            // accepts TCP and never replies.
            let ping = redis::cmd("PING");
            let reply = ping.query_async::<String>(&mut conn);
            tokio::time::timeout(Duration::from_secs(30), reply)
                .await
                .map_err(|_| "cluster: PING timed out after 30s during construction".to_string())?
                .map_err(|e| e.to_string())?;
            Ok(pool)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn default_options_are_sixteen_connections_and_thirty_seconds() {
            let options = RedisOptions::default();
            assert_eq!(options.max_size, 16);
            assert_eq!(options.response_timeout, RESPONSE_TIMEOUT);
        }

        #[test]
        fn pool_status_reports_the_configured_size_before_any_connection() {
            let pool = deadpool_redis::Config::from_url("redis://127.0.0.1:1")
                .builder()
                .unwrap()
                .max_size(3)
                .runtime(Runtime::Tokio1)
                .build()
                .unwrap();
            let status = pool_status(pool.status());
            assert_eq!(status, RedisPoolStatus { max_size: 3, size: 0, available: 0 });
        }

        #[cfg(feature = "redis-sentinel")]
        #[test]
        fn the_first_sentinel_url_supplies_the_master_settings() {
            use deadpool_redis::sentinel::TlsMode;

            let info = sentinel::master_node_info(&["rediss://user:pass@127.0.0.1:26379/2"])
                .expect("a Sentinel URL yields master connection info");
            assert!(matches!(info.tls_mode, Some(TlsMode::Secure)));
            let redis = info.redis_connection_info.expect("redis settings");
            assert_eq!(redis.username.as_deref(), Some("user"));
            assert_eq!(redis.password.as_deref(), Some("pass"));
            assert_eq!(redis.db, 2);

            let info = sentinel::master_node_info(&["redis://127.0.0.1:26379"]).unwrap();
            assert!(info.tls_mode.is_none());
            assert!(sentinel::master_node_info(&[]).is_none());
        }
    }
}

#[cfg(feature = "memcache")]
pub mod memcache {
    use std::time::{SystemTime, UNIX_EPOCH};

    use memcache::{Client, CommandError, MemcacheError};

    /// The binary protocol's "increment/decrement on a non-numeric value"
    /// status; the crate leaves protocol statuses it has no name for as
    /// `Unknown`.
    pub const NON_NUMERIC_COUNTER: u16 = 0x0006;

    /// `host:port` is what users type; the URL parser needs a scheme.
    pub fn normalize(addr: &str) -> String {
        if addr.contains("://") { addr.to_string() } else { format!("memcache://{addr}") }
    }

    /// The wire expiration for a positive TTL: beyond 30 days the protocol
    /// switches meaning and the value is an absolute unix timestamp instead
    /// of an offset. Both forms are `u32`, hence the saturation.
    pub fn wire_expiration(seconds: u64) -> u32 {
        const THIRTY_DAYS: u64 = 60 * 60 * 24 * 30;
        if seconds > THIRTY_DAYS {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
            return now.saturating_add(seconds).min(u32::MAX as u64) as u32;
        }
        seconds as u32
    }

    /// The wire expiration for a signed TTL, or `None` for "delete the key
    /// now": memcached's `0` means *never expires*, so a non-positive TTL
    /// cannot be sent at all.
    pub fn expiration(seconds: i64) -> Option<u32> {
        if seconds <= 0 { None } else { Some(wire_expiration(seconds as u64)) }
    }

    /// Make sure `key` holds a counter, creating it at 0 when it is absent.
    ///
    /// Neither `increment` nor `decrement` does this on its own: asked for a
    /// missing key, memcached *creates it at 0 and returns 0 without applying
    /// the delta* (the binary protocol's initial-value semantic). Costs one
    /// extra round trip per increment.
    pub fn create_counter(client: &Client, key: &str) -> Result<(), MemcacheError> {
        match client.add(key, "0", 0) {
            Ok(()) => Ok(()),
            // Already there — all we wanted. (The text protocol reports this
            // as a `NOT_STORED` reply the client maps to `Ok(())`; the binary
            // one as `KeyExists`.)
            Err(MemcacheError::CommandError(CommandError::KeyExists)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn bare_host_port_gets_a_scheme() {
            assert_eq!(normalize("127.0.0.1:11211"), "memcache://127.0.0.1:11211");
            assert_eq!(normalize("memcache://host:11211"), "memcache://host:11211");
        }

        #[test]
        fn non_positive_ttls_delete() {
            assert_eq!(expiration(-5), None);
            assert_eq!(expiration(0), None);
        }

        #[test]
        fn short_ttls_are_offsets() {
            assert_eq!(wire_expiration(1), 1);
            assert_eq!(expiration(30), Some(30));
            // Exactly 30 days is still an offset; the protocol switches *above* it.
            assert_eq!(wire_expiration(60 * 60 * 24 * 30), 2_592_000);
        }

        #[test]
        fn long_ttls_become_absolute_timestamps() {
            let before = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
            let seconds = 60 * 60 * 24 * 31;
            let absolute = wire_expiration(seconds) as u64;
            assert!(absolute >= before + seconds, "{absolute} < {before} + {seconds}");
            assert!(absolute <= before + seconds + 5, "{absolute}");
        }

        #[test]
        fn absurd_ttls_saturate_instead_of_wrapping() {
            assert_eq!(wire_expiration(u64::MAX), u32::MAX);
            assert_eq!(expiration(i64::MAX), Some(u32::MAX));
        }
    }
}
