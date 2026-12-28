// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! PostgreSQL pool (deadpool-postgres).
//!
//! `?` placeholders in the SQL (what [`QuerySet`](crate::QuerySet) emits) are
//! rewritten to PostgreSQL's `$1 … $n` before execution.
//!
//! # Prepared-statement cache
//!
//! `CheckedConn::query` / `execute` run through `prepare_cached`: prepared
//! statements are cached per connection, keyed by (SQL text, parameter types).
//! `QuerySet` binds `LIMIT` / `OFFSET` as parameters, so paging does not grow
//! the cache. Truly dynamic SQL (a varying `filter_in` list length, a raw
//! `filter` string, hand-written SQL) still adds an entry per distinct text —
//! the cache itself has no eviction. If DDL invalidates cached plans, clear
//! it with `pool.manager().statement_caches.clear()`.
//!
//! # Transactions
//!
//! Transactions must run on a connection held from `Pool::get()`: statements
//! sent through the `Pool` itself may each land on a different connection.
//! `CheckedConn::begin` / `commit` / `rollback` issue `BEGIN` / `COMMIT` /
//! `ROLLBACK`. A `CheckedConn` dropped mid-transaction spawns a `ROLLBACK` on
//! the current tokio runtime before the connection returns to the pool;
//! without a runtime (or during shutdown) it cannot, and the connection
//! returns with the transaction open. Only transactions started with
//! `begin()` are tracked — a raw `execute("BEGIN", &[])` is invisible to the
//! drop hook. Always end a transaction with `commit()` or `rollback()`.
//! `CheckedConn` implements [`Db`], so `Model` / `QuerySet` calls can run
//! inside the transaction by passing `&conn`.
//!
//! # TLS
//!
//! `Pool::connect_tls` needs the `postgres-tls` feature and uses the bundled
//! Mozilla roots. `Pool::connect_tls_with` takes a caller-supplied
//! `rustls::ClientConfig` (build it from the `bee_orm::rustls` re-export) for
//! private CAs, client certificates or a custom verifier.
//!
//! ```no_run
//! # async fn demo() -> Result<(), bee_orm::OrmError> {
//! use bee_orm::pool::postgres::Pool;
//!
//! let pool = Pool::connect("postgres://user:pass@localhost:5432/app", 16)?;
//! let rows = pool
//!     .query("SELECT name FROM users WHERE age > ?", &[bee_orm::Value::from(18)])
//!     .await?;
//! # Ok(())
//! # }
//! ```

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use deadpool_postgres::{Manager, ManagerConfig, Pool as DeadpoolPool, Timeouts};

use super::{PoolStatus, Row, conn_err, query_err};
use crate::{Db, Dialect, OrmError, Result, Value};

mod convert;
use convert::*;

/// A cloneable handle to a deadpool PostgreSQL pool.
#[derive(Clone)]
pub struct Pool {
    inner: DeadpoolPool,
}

impl Pool {
    /// `dsn` is anything `tokio_postgres::Config` accepts, e.g.
    /// `"postgres://user:pass@host:5432/db"` or `"host=… user=… dbname=…"`.
    pub fn connect(dsn: &str, max_size: u32) -> Result<Self> {
        let pg: tokio_postgres::Config = dsn.parse().map_err(conn_err)?;
        let manager = Manager::from_config(pg, tokio_postgres::NoTls, ManagerConfig::default());
        let inner = DeadpoolPool::builder(manager)
            .max_size(max_size.max(1) as usize)
            // ponytail: fixed timeouts — turn into a PoolConfig parameter when a
            // caller needs other values.
            .timeouts(Timeouts {
                wait: Some(Duration::from_secs(30)),
                create: Some(Duration::from_secs(10)),
                recycle: None,
            })
            // deadpool only enforces the timeouts above when a runtime is
            // named; without this line every `connect` fails at build time.
            .runtime(deadpool_postgres::Runtime::Tokio1)
            .build()
            .map_err(conn_err)?;
        Ok(Self { inner })
    }

    /// Like [`Pool::connect`], with TLS driven by the DSN's `sslmode`
    /// (tokio-postgres default: `prefer`; `sslmode=disable` performs no TLS).
    ///
    /// Verification uses the bundled Mozilla roots (ring provider); for a
    /// caller-supplied [`rustls::ClientConfig`] (private CA, custom verifier)
    /// use [`connect_tls_with`](Pool::connect_tls_with).
    #[cfg(feature = "postgres-tls")]
    pub fn connect_tls(dsn: &str, max_size: u32) -> Result<Self> {
        Self::connect_tls_with(dsn, max_size, rustls_client_config()?)
    }

    /// [`connect_tls`](Pool::connect_tls) with a caller-supplied
    /// [`rustls::ClientConfig`] — the injection point for private CAs and
    /// test verifiers.
    ///
    /// Build the config from the re-exported `bee_orm::rustls` so it is the
    /// exact version this pool links against (`ClientConfig` is `Clone`:
    /// one config can serve several pools).
    #[cfg(feature = "postgres-tls")]
    pub fn connect_tls_with(
        dsn: &str,
        max_size: u32,
        config: rustls::ClientConfig,
    ) -> Result<Self> {
        let pg: tokio_postgres::Config = dsn.parse().map_err(conn_err)?;
        let tls = tokio_postgres_rustls::MakeRustlsConnect::new(config);
        let manager = Manager::from_config(pg, tls, ManagerConfig::default());
        let inner = DeadpoolPool::builder(manager)
            .max_size(max_size.max(1) as usize)
            // ponytail: fixed timeouts — turn into a PoolConfig parameter when a
            // caller needs other values.
            .timeouts(Timeouts {
                wait: Some(Duration::from_secs(30)),
                create: Some(Duration::from_secs(10)),
                recycle: None,
            })
            // deadpool only enforces the timeouts above when a runtime is
            // named; without this line every `connect` fails at build time.
            .runtime(deadpool_postgres::Runtime::Tokio1)
            .build()
            .map_err(conn_err)?;
        Ok(Self { inner })
    }

    /// Check out one connection. Hold it for the length of a transaction
    /// (`begin` … `commit` / `rollback`).
    pub async fn get(&self) -> Result<CheckedConn> {
        let conn = self.inner.get().await.map_err(pool_err)?;
        Ok(CheckedConn { conn: Some(conn), in_transaction: AtomicBool::new(false) })
    }

    pub async fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        self.get().await?.query(sql, params).await
    }

    /// Returns the number of affected rows.
    pub async fn execute(&self, sql: &str, params: &[Value]) -> Result<u64> {
        self.get().await?.execute(sql, params).await
    }

    /// Pool statistics: `max_size`, `size` (open connections), `available`,
    /// `waiting`.
    pub fn status(&self) -> deadpool_postgres::Status {
        self.inner.status()
    }

    /// Pool occupancy in the crate-wide [`PoolStatus`] shape.
    pub fn pool_status(&self) -> PoolStatus {
        let status = self.inner.status();
        PoolStatus {
            max_size: status.max_size,
            size: Some(status.size),
            available: Some(status.available),
        }
    }
}

/// Wait-timeout errors get a distinct message; every other pool error keeps
/// the driver's text.
fn pool_err(e: deadpool_postgres::PoolError) -> OrmError {
    match e {
        deadpool_postgres::PoolError::Timeout(deadpool_postgres::TimeoutType::Wait) => {
            OrmError::ConnectionError(
                "pool exhausted: timed out waiting for a connection (postgres, 30s)".into(),
            )
        }
        e => conn_err(e),
    }
}

#[async_trait]
impl Db for Pool {
    fn dialect(&self) -> Option<Dialect> {
        Some(Dialect::Postgres)
    }

    async fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        Pool::query(self, sql, params).await
    }

    async fn execute(&self, sql: &str, params: &[Value]) -> Result<u64> {
        Pool::execute(self, sql, params).await
    }

    /// `INSERT … RETURNING *` — the stored row, read on the one connection
    /// that ran the statement.
    async fn insert_returning(
        &self,
        _table: &str,
        _pk_column: &str,
        sql: &str,
        params: &[Value],
    ) -> Result<Option<Row>> {
        let sql = format!("{sql} RETURNING *");
        Ok(Pool::query(self, &sql, params).await?.into_iter().next())
    }
}

/// A checked-out PostgreSQL connection, returned to the pool on drop.
pub struct CheckedConn {
    conn: Option<deadpool_postgres::Object>,
    in_transaction: AtomicBool,
}

impl CheckedConn {
    fn client(&self) -> &deadpool_postgres::Object {
        self.conn.as_ref().expect("connection is taken only in Drop")
    }

    pub async fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        let statement = self.client().prepare_cached(&pg_sql(sql)).await.map_err(query_err)?;
        let rows = self.client().query(&statement, &bind(params)).await.map_err(query_err)?;
        rows.iter().map(row_to_json).collect()
    }

    pub async fn execute(&self, sql: &str, params: &[Value]) -> Result<u64> {
        let statement = self.client().prepare_cached(&pg_sql(sql)).await.map_err(query_err)?;
        self.client().execute(&statement, &bind(params)).await.map_err(query_err)
    }

    /// `BEGIN` on this connection. See the module docs on transactions.
    pub async fn begin(&self) -> Result<()> {
        self.execute("BEGIN", &[]).await?;
        self.in_transaction.store(true, Ordering::Relaxed);
        Ok(())
    }

    /// `COMMIT` the transaction started with [`CheckedConn::begin`].
    pub async fn commit(&self) -> Result<()> {
        self.execute("COMMIT", &[]).await?;
        self.in_transaction.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// `ROLLBACK` the transaction started with [`CheckedConn::begin`].
    pub async fn rollback(&self) -> Result<()> {
        self.execute("ROLLBACK", &[]).await?;
        self.in_transaction.store(false, Ordering::Relaxed);
        Ok(())
    }
}

#[async_trait]
impl Db for CheckedConn {
    fn dialect(&self) -> Option<Dialect> {
        Some(Dialect::Postgres)
    }

    async fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        CheckedConn::query(self, sql, params).await
    }

    async fn execute(&self, sql: &str, params: &[Value]) -> Result<u64> {
        CheckedConn::execute(self, sql, params).await
    }

    /// `INSERT … RETURNING *` — the stored row, read on this connection.
    async fn insert_returning(
        &self,
        _table: &str,
        _pk_column: &str,
        sql: &str,
        params: &[Value],
    ) -> Result<Option<Row>> {
        let sql = format!("{sql} RETURNING *");
        Ok(CheckedConn::query(self, &sql, params).await?.into_iter().next())
    }
}

impl Drop for CheckedConn {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else { return };
        if !self.in_transaction.load(Ordering::Relaxed) {
            return; // dropped here: straight back to the pool
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = conn.execute("ROLLBACK", &[]).await;
                // `conn` dropped here: returned to the pool after the rollback
            });
        }
        // No runtime: best effort — the connection returns with the
        // transaction open. Documented, not an error path.
    }
}

/// Bundled Mozilla roots (webpki-roots). The crypto provider is named
/// explicitly on purpose: workspace builds enable both rustls providers
/// (aws-lc-rs through other crates, ring here) and `ClientConfig::builder()`
/// panics when the process-level default is ambiguous.
/// `MakeRustlsConnect::with_webpki_roots()` has the same hazard — it
/// documents that it uses the process default.
#[cfg(feature = "postgres-tls")]
fn rustls_client_config() -> Result<rustls::ClientConfig> {
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(conn_err)?
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth();
    Ok(config)
}

#[cfg(test)]
mod tests;
