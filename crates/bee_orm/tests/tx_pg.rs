// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
#![cfg(feature = "postgres")]
//! PostgreSQL transaction integration tests for `Db for CheckedConn`. Each
//! test is a no-op (with a skip notice) unless `BEE_ORM_PG_DSN` is set.
mod common;

use std::time::Duration;

use bee_orm::pool::postgres::Pool;
use bee_orm::{Model, OrmError};

// One table per test: tests run in parallel and must not share a fixture.
#[derive(Model, Debug, Clone, PartialEq)]
#[bee(table = "it_pg_tx_commit")]
struct TxCommit {
    #[bee(pk, auto)]
    id: i64,
    name: String,
    age: Option<i32>,
}

#[derive(Model, Debug, Clone, PartialEq)]
#[bee(table = "it_pg_tx_drop")]
struct TxDrop {
    #[bee(pk, auto)]
    id: i64,
    name: String,
    age: Option<i32>,
}

#[derive(Model, Debug, Clone, PartialEq)]
#[bee(table = "it_pg_tx_rollback")]
struct TxRollback {
    #[bee(pk, auto)]
    id: i64,
    name: String,
    age: Option<i32>,
}

async fn setup(dsn: &str, table: &str) -> Result<Pool, OrmError> {
    let pool = Pool::connect(dsn, 1)?;
    pool.execute(&format!("DROP TABLE IF EXISTS {table}"), &[]).await?;
    pool.execute(
        &format!(
            "CREATE TABLE {table} (id BIGSERIAL PRIMARY KEY, \
             name TEXT NOT NULL, age INTEGER)"
        ),
        &[],
    )
    .await?;
    Ok(pool)
}

#[tokio::test]
async fn model_and_queryset_operations_run_on_transaction_connection() -> Result<(), OrmError> {
    let Some(dsn) = common::dsn("BEE_ORM_PG_DSN") else { return Ok(()) };
    let pool = setup(&dsn, "it_pg_tx_commit").await?;
    let conn = pool.get().await?;
    conn.begin().await?;

    let alice = TxCommit { id: 0, name: "alice".into(), age: Some(30) };
    assert_eq!(alice.insert(&conn).await?, 1);
    let found = TxCommit::query().filter_eq("name", "alice")?.one(&conn).await?.unwrap();
    assert_ne!(found.id, 0);
    assert_eq!(found.name, "alice");
    assert_eq!(TxCommit::query().count(&conn).await?, 1);

    let mut edited = found.clone();
    edited.age = Some(31);
    assert_eq!(edited.update(&conn).await?, 1);

    // `create` exercises insert_returning_auto (PostgreSQL: INSERT ... RETURNING)
    // on the same transaction connection.
    let created = TxCommit { id: 0, name: "bob".into(), age: None }.create(&conn).await?;
    assert_ne!(created.id, 0);
    assert_eq!(created.name, "bob");
    assert_eq!(TxCommit::query().count(&conn).await?, 2);

    conn.commit().await?;
    drop(conn);

    assert_eq!(TxCommit::query().count(&pool).await?, 2);
    let alicia = TxCommit::query().filter_eq("name", "alice")?.one(&pool).await?.unwrap();
    assert_eq!(alicia.age, Some(31));
    let bob = TxCommit::query().filter_eq("id", created.id)?.one(&pool).await?.unwrap();
    assert_eq!(bob, created);
    Ok(())
}

#[tokio::test]
async fn dropped_uncommitted_checked_conn_rolls_back_orm_writes() -> Result<(), OrmError> {
    let Some(dsn) = common::dsn("BEE_ORM_PG_DSN") else { return Ok(()) };
    let pool = setup(&dsn, "it_pg_tx_drop").await?;
    {
        let conn = pool.get().await?;
        conn.begin().await?;
        let user = TxDrop { id: 0, name: "alice".into(), age: Some(30) };
        assert_eq!(user.insert(&conn).await?, 1);
        assert_eq!(TxDrop::query().count(&conn).await?, 1);
        // No commit: Drop spawns the ROLLBACK on the current runtime.
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(TxDrop::query().count(&pool).await?, 0);
    Ok(())
}

#[tokio::test]
async fn explicit_rollback_discards_orm_writes() -> Result<(), OrmError> {
    let Some(dsn) = common::dsn("BEE_ORM_PG_DSN") else { return Ok(()) };
    let pool = setup(&dsn, "it_pg_tx_rollback").await?;
    let conn = pool.get().await?;
    conn.begin().await?;
    let user = TxRollback { id: 0, name: "alice".into(), age: Some(30) };
    assert_eq!(user.insert(&conn).await?, 1);
    assert_eq!(TxRollback::query().count(&conn).await?, 1);
    conn.rollback().await?;
    assert_eq!(TxRollback::query().count(&conn).await?, 0);
    drop(conn);
    assert_eq!(TxRollback::query().count(&pool).await?, 0);
    Ok(())
}
