// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! Statement helpers for the MySQL pool. Multi-statement insert read-backs
//! hold the connection lock for the whole sequence so concurrent tasks sharing
//! a `CheckedConn` cannot interleave statements.

use mysql_async::prelude::Queryable;
use serde_json::Value as Json;

use super::{CheckedConn, bind, row_to_json};
use crate::pool::query_err;
use crate::{Result, Row, Value};

/// Run a query on `conn`; the caller holds the connection lock.
pub(super) async fn query_conn(
    conn: &mut mysql_async::Conn,
    sql: &str,
    params: &[Value],
) -> Result<Vec<Row>> {
    let rows: Vec<mysql_async::Row> = conn.exec(sql, bind(params)).await.map_err(query_err)?;
    Ok(rows.into_iter().map(row_to_json).collect())
}

/// Run a statement on `conn`, returning affected rows; the caller holds the
/// connection lock.
pub(super) async fn execute_conn(
    conn: &mut mysql_async::Conn,
    sql: &str,
    params: &[Value],
) -> Result<u64> {
    conn.exec_drop(sql, bind(params)).await.map_err(query_err)?;
    Ok(conn.affected_rows())
}

async fn insert_returning_conn(
    conn: &mut mysql_async::Conn,
    table: &str,
    pk_column: &str,
    sql: &str,
    params: &[Value],
) -> Result<Option<Row>> {
    execute_conn(conn, sql, params).await?;
    let auto = "SELECT COUNT(*) AS n FROM information_schema.columns \
                WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? \
                AND COLUMN_NAME = ? AND EXTRA LIKE '%auto_increment%'";
    let args = [Value::Text(table.to_owned()), Value::Text(pk_column.to_owned())];
    let found = query_conn(conn, auto, &args)
        .await?
        .first()
        .and_then(|row| row.get("n"))
        .and_then(Json::as_i64)
        .unwrap_or(0);
    if found == 0 {
        return Ok(None);
    }
    read_back_auto_conn(conn, table, pk_column).await
}

async fn insert_returning_auto_conn(
    conn: &mut mysql_async::Conn,
    table: &str,
    pk_column: &str,
    auto_increment: Option<bool>,
    sql: &str,
    params: &[Value],
) -> Result<Option<Row>> {
    match auto_increment {
        None => insert_returning_conn(conn, table, pk_column, sql, params).await,
        Some(false) => {
            execute_conn(conn, sql, params).await?;
            Ok(None)
        }
        Some(true) => {
            execute_conn(conn, sql, params).await?;
            read_back_auto_conn(conn, table, pk_column).await
        }
    }
}

/// Read the row just inserted on `conn` back by `LAST_INSERT_ID()`.
async fn read_back_auto_conn(
    conn: &mut mysql_async::Conn,
    table: &str,
    pk_column: &str,
) -> Result<Option<Row>> {
    let rows = query_conn(conn, "SELECT LAST_INSERT_ID() AS id", &[]).await?;
    let Some(pk) = rows.first().and_then(|row| row.get("id")).and_then(Json::as_i64) else {
        return Ok(None);
    };
    let select = format!("SELECT * FROM {table} WHERE {pk_column} = ? LIMIT 1");
    Ok(query_conn(conn, &select, &[Value::Int(pk)]).await?.into_iter().next())
}

/// Insert and read back on `checked`, holding the connection mutex across the
/// whole sequence so concurrent tasks cannot interleave statements. Shared by
/// `Pool` and `CheckedConn` so both do it on one connection.
pub(super) async fn insert_returning_on(
    checked: &CheckedConn,
    table: &str,
    pk_column: &str,
    sql: &str,
    params: &[Value],
) -> Result<Option<Row>> {
    let mut conn = checked.conn.lock().await;
    insert_returning_conn(&mut conn, table, pk_column, sql, params).await
}

/// [`insert_returning_on`] honouring the model's `auto_increment` hint; one
/// lock covers the insert, probe and read-back.
pub(super) async fn insert_returning_auto_on(
    checked: &CheckedConn,
    table: &str,
    pk_column: &str,
    auto_increment: Option<bool>,
    sql: &str,
    params: &[Value],
) -> Result<Option<Row>> {
    let mut conn = checked.conn.lock().await;
    insert_returning_auto_conn(&mut conn, table, pk_column, auto_increment, sql, params).await
}
