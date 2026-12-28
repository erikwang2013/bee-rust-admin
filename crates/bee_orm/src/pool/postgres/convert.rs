// Copyright (c) 2026 erik <erik@erik.xyz> — https://erik.xyz
//! PostgreSQL value encoding/decoding and `?` placeholder rewriting, split
//! out of `postgres.rs` to keep that file under the line ceiling.

use serde_json::Value as Json;
use tokio_postgres::types::ToSql;

use super::{Row, query_err};
use crate::{OrmError, Result, Value};

pub(super) fn bind(params: &[Value]) -> Vec<&(dyn ToSql + Sync)> {
    params.iter().map(|p| p as &(dyn ToSql + Sync)).collect()
}

/// Rewrite `?` placeholders into `$1 … $n`.
///
/// ponytail: blind replace — `QuerySet` only ever emits `?` as placeholders,
/// and raw `filter()` strings are trusted constants. A literal `?` inside a
/// string literal in hand-written SQL would be rewritten too.
pub(super) fn pg_sql(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 8);
    let mut n = 0u32;
    for c in sql.chars() {
        if c == '?' {
            n += 1;
            out.push('$');
            out.push_str(&n.to_string());
        } else {
            out.push(c);
        }
    }
    out
}

pub(super) fn row_to_json(row: &tokio_postgres::Row) -> Result<Row> {
    let mut out = Row::new();
    for (i, col) in row.columns().iter().enumerate() {
        out.insert(col.name().to_string(), value(row, i)?);
    }
    Ok(out)
}

/// Decodes one cell. Unsupported column types (arrays, uuid, inet, time,
/// enums, …) and failed decodes are errors, never silently `Json::Null` — a
/// `null` cell must mean SQL NULL. Date/time and numeric decode with the
/// `chrono` / `rust_decimal` features on.
fn value(row: &tokio_postgres::Row, i: usize) -> Result<Json> {
    let column = &row.columns()[i];
    match column.type_().name() {
        "bool" => opt::<bool>(row.try_get(i)),
        "int2" => opt::<i16>(row.try_get(i)),
        "int4" => opt::<i32>(row.try_get(i)),
        "int8" => opt::<i64>(row.try_get(i)),
        "float4" => opt::<f32>(row.try_get(i)),
        "float8" => opt::<f64>(row.try_get(i)),
        "json" | "jsonb" => json_pass(row.try_get(i)),
        "bytea" => opt::<Vec<u8>>(row.try_get(i)),
        #[cfg(feature = "chrono")]
        "date" => serde_opt::<chrono::NaiveDate>(row.try_get(i)),
        #[cfg(feature = "chrono")]
        "timestamp" => serde_opt::<chrono::NaiveDateTime>(row.try_get(i)),
        #[cfg(feature = "chrono")]
        "timestamptz" => serde_opt::<chrono::DateTime<chrono::Utc>>(row.try_get(i)),
        #[cfg(feature = "rust_decimal")]
        "numeric" => serde_opt::<rust_decimal::Decimal>(row.try_get(i)),
        // text, varchar, char(n), name, unknown …
        "text" | "varchar" | "bpchar" | "name" | "unknown" => opt::<String>(row.try_get(i)),
        other => Err(OrmError::QueryError(format!(
            "postgres: unsupported column type `{other}` for column `{}`",
            column.name()
        ))),
    }
}

fn opt<T: Into<Json>>(v: std::result::Result<Option<T>, tokio_postgres::Error>) -> Result<Json> {
    match v {
        Ok(Some(value)) => Ok(value.into()),
        Ok(None) => Ok(Json::Null),
        Err(e) => Err(query_err(e)),
    }
}

/// [`opt`] for the serde-typed cells (chrono / rust_decimal): the cell is the
/// value's serde JSON form, which `decode` parses back symmetrically.
#[cfg(any(feature = "chrono", feature = "rust_decimal"))]
fn serde_opt<T: serde::Serialize>(
    v: std::result::Result<Option<T>, tokio_postgres::Error>,
) -> Result<Json> {
    match v {
        Ok(Some(value)) => serde_json::to_value(value).map_err(query_err),
        Ok(None) => Ok(Json::Null),
        Err(e) => Err(query_err(e)),
    }
}

/// [`opt`] for `json` / `jsonb`, with one normalisation: a JSON *string* is
/// re-serialized (`"hi"`, quotes included), because sqlite stores the TEXT
/// form and mysql hands bytes — a bare `hi` cell would be indistinguishable
/// from a plain TEXT column, and `decode` parses the serialized form for a
/// `serde_json::Value` field. For the same reason a JSON `null` document is
/// re-serialized as the text `null`: SQL NULL *is* the `Json::Null` cell, and
/// `Option<serde_json::Value>` must keep the two apart. Objects, arrays and
/// the remaining scalars pass through as-is. A `String`-typed field over a
/// `json` column therefore sees the quoted form; declare the field
/// `serde_json::Value` (the `SqlType::Json` spelling).
pub(super) fn json_pass(
    v: std::result::Result<Option<Json>, tokio_postgres::Error>,
) -> Result<Json> {
    match v {
        Ok(Some(Json::String(s))) => Ok(Json::String(Json::String(s).to_string())),
        Ok(Some(Json::Null)) => Ok(Json::String("null".to_string())),
        Ok(Some(other)) => Ok(other),
        Ok(None) => Ok(Json::Null),
        Err(e) => Err(query_err(e)),
    }
}

/// Encode `Value` for the PostgreSQL wire, choosing the binary format from the
/// column's type as reported by the prepared statement.
///
/// Integers are narrowed to the target type and **never truncated**: an
/// out-of-range value is an error.
impl ToSql for Value {
    fn to_sql(
        &self,
        ty: &tokio_postgres::types::Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> std::result::Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        use tokio_postgres::types::IsNull;
        match (self, ty.name()) {
            (Value::Null, _) => Ok(IsNull::Yes),
            (Value::Bool(v), "bool") => {
                out.extend_from_slice(&[u8::from(*v)]);
                Ok(IsNull::No)
            }
            (Value::Int(v), "int2") => {
                out.extend_from_slice(
                    &i16::try_from(*v).map_err(|_| range_error(v, "int2"))?.to_be_bytes(),
                );
                Ok(IsNull::No)
            }
            (Value::Int(v), "int4") => {
                out.extend_from_slice(
                    &i32::try_from(*v).map_err(|_| range_error(v, "int4"))?.to_be_bytes(),
                );
                Ok(IsNull::No)
            }
            (Value::Int(v), "int8") => {
                out.extend_from_slice(&v.to_be_bytes());
                Ok(IsNull::No)
            }
            (Value::Float(v), "float4") => {
                out.extend_from_slice(&narrow_f32(*v)?.to_be_bytes());
                Ok(IsNull::No)
            }
            (Value::Float(v), "float8") => {
                out.extend_from_slice(&v.to_be_bytes());
                Ok(IsNull::No)
            }
            (Value::Text(v), "text" | "varchar" | "bpchar" | "name" | "unknown") => {
                out.extend_from_slice(v.as_bytes());
                Ok(IsNull::No)
            }
            (Value::Bytes(v), "bytea") => {
                out.extend_from_slice(v);
                Ok(IsNull::No)
            }
            // The server infers the parameter type at prepare; the driver's
            // serde_json impl emits the text form (jsonb gets its version
            // byte), so `Value::Json` binds to both json and jsonb columns.
            (Value::Json(v), "json" | "jsonb") => v.to_sql(ty, out),
            #[cfg(feature = "chrono")]
            (Value::Date(d), "date") => d.to_sql(ty, out),
            #[cfg(feature = "chrono")]
            (Value::DateTime(dt), "timestamp") => dt.to_sql(ty, out),
            #[cfg(feature = "chrono")]
            (Value::DateTimeUtc(dt), "timestamptz") => dt.to_sql(ty, out),
            #[cfg(feature = "rust_decimal")]
            (Value::Decimal(d), "numeric") => d.to_sql(ty, out),
            (value, target) => Err(mismatch_error(value, target)),
        }
    }

    fn accepts(_ty: &tokio_postgres::types::Type) -> bool {
        true
    }

    /// Equivalent to what `postgres_types::to_sql_checked!()` generates, with
    /// the `accepts` check folded out: this impl accepts every type and reports
    /// a mismatch from `to_sql` instead (messages name the offending column
    /// type).
    fn to_sql_checked(
        &self,
        ty: &tokio_postgres::types::Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> std::result::Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        self.to_sql(ty, out)
    }
}

/// Narrow `f64` to `f32`, rejecting conversions that lose the value entirely:
/// overflow to infinity, underflow to zero. In-range rounding is unavoidable
/// and allowed.
fn narrow_f32(value: f64) -> std::result::Result<f32, Box<dyn std::error::Error + Sync + Send>> {
    let narrowed = value as f32;
    let lost = (narrowed.is_infinite() && value.is_finite()) || (narrowed == 0.0 && value != 0.0);
    if lost { Err(range_error(value, "float4")) } else { Ok(narrowed) }
}

fn range_error(
    value: impl std::fmt::Display,
    target: &str,
) -> Box<dyn std::error::Error + Sync + Send> {
    format!("value `{value}` does not fit PostgreSQL {target}").into()
}

/// Names the variant only — never the data — so error messages cannot leak
/// values.
fn mismatch_error(value: &Value, target: &str) -> Box<dyn std::error::Error + Sync + Send> {
    let kind = match value {
        Value::Null => "Null",
        Value::Bool(_) => "Bool",
        Value::Int(_) => "Int",
        Value::Float(_) => "Float",
        Value::Text(_) => "Text",
        Value::Bytes(_) => "Bytes",
        Value::Json(_) => "Json",
        #[cfg(feature = "chrono")]
        Value::Date(_) => "Date",
        #[cfg(feature = "chrono")]
        Value::DateTime(_) => "DateTime",
        #[cfg(feature = "chrono")]
        Value::DateTimeUtc(_) => "DateTimeUtc",
        #[cfg(feature = "rust_decimal")]
        Value::Decimal(_) => "Decimal",
    };
    format!("cannot bind Value::{kind} as PostgreSQL {target}").into()
}
