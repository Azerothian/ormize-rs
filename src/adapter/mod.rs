//! Database adapters: where ormize's statements run.
//!
//! ormize builds every statement with [sea-query](https://docs.rs/sea-query)
//! (an ORM-free SQL builder) and hands it, rendered for the connection's
//! [`Backend`], to a [`Connection`]. An adapter only executes: it binds the
//! values, runs the SQL, decodes rows to the column types asked for, and
//! opens transactions (savepoints when nested).
//!
//! - [`sea_orm`] (feature `sea-orm`, default): a SeaORM `DatabaseConnection`.
//!   Models described from SeaORM entities ([`crate::entity::model`]) keep
//!   running through the entity's own query API.
//! - [`diesel`] (feature `diesel`): a `diesel-async` + `deadpool` pool of
//!   Postgres (`AsyncPgConnection`), MySQL (`AsyncMysqlConnection`), or SQLite
//!   (`AsyncSqliteConnection` via `SyncConnectionWrapper`). Postgres and MySQL
//!   run natively async on Tokio.
//!
//! - [`replicas`]: a primary with read replicas ([`replicas::ReadReplicas`]),
//!   over connections of any adapter.
//! - [`pooling`]: behind a Postgres pooler in transaction mode (PgBouncer,
//!   Supavisor) without prepared statement support
//!   ([`pooling::transaction_pooling`]).
//!
//! Models from gqlize [`crate::Definition`]s, or described from Diesel tables
//! ([`diesel::model`]), run through [`crate::table::TableEntity`] on any
//! adapter.

use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use sea_query::{ColumnType, Value as SqlValue};

use crate::OrmError;

#[cfg(feature = "diesel")]
pub mod diesel;
pub mod pooling;
pub mod replicas;
#[cfg(feature = "sea-orm")]
pub mod sea_orm;

pub use pooling::{transaction_pooling, TransactionPooling};

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The SQL dialect a connection speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    Sqlite,
    Postgres,
    MySql,
}

impl Backend {
    /// A query (`SELECT` / `INSERT` / `UPDATE` / `DELETE`) rendered for this
    /// backend, with its values bound (`$n` on Postgres, `?` elsewhere).
    pub fn build<S: sea_query::QueryStatementWriter>(self, s: &S) -> Stmt {
        let (sql, values) = match self {
            Backend::Sqlite => s.build(sea_query::SqliteQueryBuilder),
            Backend::Postgres => s.build(sea_query::PostgresQueryBuilder),
            Backend::MySql => s.build(sea_query::MysqlQueryBuilder),
        };
        Stmt {
            sql,
            values: values.0,
        }
    }

    /// A schema statement (`CREATE TABLE`, ...) rendered for this backend.
    pub fn build_schema<S: sea_query::SchemaStatementBuilder>(self, s: &S) -> Stmt {
        let sql = match self {
            Backend::Sqlite => s.build(sea_query::SqliteQueryBuilder),
            Backend::Postgres => s.build(sea_query::PostgresQueryBuilder),
            Backend::MySql => s.build(sea_query::MysqlQueryBuilder),
        };
        Stmt::raw(sql)
    }

    /// Whether `INSERT ... RETURNING` is available (SQLite 3.35+, Postgres).
    pub fn returning(self) -> bool {
        self != Backend::MySql
    }
}

/// One statement and its bound values.
#[derive(Debug, Clone, PartialEq)]
pub struct Stmt {
    pub sql: String,
    pub values: Vec<SqlValue>,
}

impl Stmt {
    pub fn new(sql: impl Into<String>, values: Vec<SqlValue>) -> Self {
        Stmt {
            sql: sql.into(),
            values,
        }
    }

    /// SQL without values.
    pub fn raw(sql: impl Into<String>) -> Self {
        Stmt::new(sql, Vec::new())
    }
}

/// A result column to decode: its name in the result set and the type to
/// decode it as.
#[derive(Debug, Clone)]
pub struct ColumnSpec {
    pub name: String,
    pub ty: ColumnType,
}

impl ColumnSpec {
    pub fn new(name: impl Into<String>, ty: ColumnType) -> Self {
        ColumnSpec {
            name: name.into(),
            ty,
        }
    }
}

/// What a statement did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecResult {
    pub rows_affected: u64,
    /// The row id an `INSERT` generated (MySQL `LAST_INSERT_ID()`, SQLite
    /// `last_insert_rowid()`); 0 when the adapter cannot tell.
    pub last_insert_id: u64,
}

/// A database connection (or pool) an adapter provides. Rows come back as
/// one value per requested [`ColumnSpec`], in order, typed as the spec says
/// (`NULL` as that type's `None`).
pub trait Connection: Send + Sync + Any {
    fn backend(&self) -> Backend;

    /// Run a statement that returns rows.
    fn query<'a>(
        &'a self,
        stmt: Stmt,
        columns: &'a [ColumnSpec],
    ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>>;

    /// Run a statement for its effect.
    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>>;

    /// Open a transaction: a real one on a pool, a savepoint inside a
    /// transaction.
    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>>;

    /// Whether this is an open transaction (the read cache skips those).
    fn in_transaction(&self) -> bool {
        false
    }

    /// For adapters that hand a model to their own ORM (the SeaORM entity
    /// path downcasts with it).
    fn as_any(&self) -> &dyn Any;

    /// Where a read that runs outside ormize's statements goes (the SeaORM
    /// entity path): this connection, or a read replica
    /// ([`replicas::ReadReplicas`]).
    fn for_reads(&self) -> &dyn Connection;

    /// Where such a write goes: this connection, or the primary.
    fn for_writes(&self) -> &dyn Connection;
}

/// An open transaction (or savepoint). Dropped without [`commit`], it rolls
/// back. Statements after `commit` / `rollback` fail.
///
/// [`commit`]: Transaction::commit
pub trait Transaction: Connection {
    fn commit(&self) -> BoxFut<'_, Result<(), OrmError>>;
    fn rollback(&self) -> BoxFut<'_, Result<(), OrmError>>;
    /// This transaction as a plain [`Connection`].
    fn connection(&self) -> &dyn Connection;
}

/// Where a statement runs: a pool or an open transaction.
pub type Db<'a> = &'a dyn Connection;

/// A shared connection (or pool) handle.
pub type Pool = Arc<dyn Connection>;

/// One-column result: the first column of the first row as an integer.
pub async fn query_u64(db: Db<'_>, stmt: Stmt) -> Result<u64, OrmError> {
    let cols = [ColumnSpec::new("n", ColumnType::BigInteger)];
    let rows = db.query(stmt, &cols).await?;
    Ok(
        match rows.into_iter().next().and_then(|r| r.into_iter().next()) {
            Some(SqlValue::BigInt(Some(n))) => n.max(0) as u64,
            _ => 0,
        },
    )
}

/// A database error as Sequelize words it on SQLite (`docs/gqlize-spec`):
/// constraint failures become `SQLITE_CONSTRAINT: ...` / `Validation error`,
/// anything else the database's own message (`db_message`) when the driver
/// exposes it, else the adapter's text.
pub fn db_error(raw: &str, db_message: Option<String>) -> OrmError {
    OrmError::msg(if raw.contains("FOREIGN KEY constraint failed") {
        "SQLITE_CONSTRAINT: FOREIGN KEY constraint failed".into()
    } else if raw.contains("UNIQUE constraint failed")
        || raw.contains("NOT NULL constraint failed")
        || raw.contains("constraint failed")
        || raw.contains("violates unique constraint")
        || raw.contains("Duplicate entry")
    {
        "Validation error".into()
    } else {
        db_message.unwrap_or_else(|| raw.to_string())
    })
}

/// A value decoded loosely (as a dynamically typed driver hands it over)
/// coerced to the column type `ty`, for adapters that cannot ask the driver
/// for a type.
pub fn coerce(ty: &ColumnType, v: SqlValue) -> SqlValue {
    use crate::convert::{null_of, parse_datetime};
    use time::{PrimitiveDateTime, UtcOffset};
    use ColumnType as T;
    use SqlValue as V;
    let v = crate::dates::canonical(v);

    let int = |v: &V| -> Option<i64> {
        match v {
            V::Bool(b) => b.map(i64::from),
            V::TinyInt(i) => i.map(i64::from),
            V::SmallInt(i) => i.map(i64::from),
            V::Int(i) => i.map(i64::from),
            V::BigInt(i) => *i,
            V::TinyUnsigned(i) => i.map(i64::from),
            V::SmallUnsigned(i) => i.map(i64::from),
            V::Unsigned(i) => i.map(i64::from),
            V::BigUnsigned(i) => i.map(|i| i as i64),
            V::Float(f) => f.map(|f| f as i64),
            V::Double(f) => f.map(|f| f as i64),
            V::Decimal(d) => d.and_then(|d| d.trunc().to_string().parse().ok()),
            V::String(s) => s.as_ref().and_then(|s| s.trim().parse().ok()),
            _ => None,
        }
    };
    let float = |v: &V| -> Option<f64> {
        match v {
            V::Float(f) => f.map(f64::from),
            V::Double(f) => *f,
            V::Decimal(d) => d.and_then(|d| d.to_string().parse().ok()),
            V::String(s) => s.as_ref().and_then(|s| s.trim().parse().ok()),
            other => int(other).map(|i| i as f64),
        }
    };
    let text = |v: V| -> Option<String> {
        match v {
            V::String(s) => s,
            V::Bytes(b) => b.map(|b| String::from_utf8_lossy(&b).into_owned()),
            V::Char(c) => c.map(String::from),
            V::Json(j) => j.map(|j| j.to_string()),
            V::Decimal(d) => d.map(|d| d.to_string()),
            V::Uuid(u) => u.map(|u| u.to_string()),
            other => {
                if is_null(&other) {
                    None
                } else {
                    crate::convert::from_db_value(other)
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| Some(String::new()))
                }
            }
        }
    };

    if is_null(&v) {
        return null_of(ty);
    }
    match ty {
        T::Boolean => V::Bool(match &v {
            V::Bool(b) => *b,
            V::String(Some(s)) => Some(matches!(s.as_str(), "1" | "t" | "true" | "TRUE")),
            other => int(other).map(|i| i != 0),
        }),
        T::TinyInteger => V::TinyInt(int(&v).map(|i| i as i8)),
        T::SmallInteger => V::SmallInt(int(&v).map(|i| i as i16)),
        T::Integer => V::Int(int(&v).map(|i| i as i32)),
        T::BigInteger => V::BigInt(int(&v)),
        T::TinyUnsigned => V::TinyUnsigned(int(&v).map(|i| i as u8)),
        T::SmallUnsigned => V::SmallUnsigned(int(&v).map(|i| i as u16)),
        T::Unsigned => V::Unsigned(int(&v).map(|i| i as u32)),
        T::BigUnsigned => V::BigUnsigned(int(&v).map(|i| i as u64)),
        T::Float => V::Float(float(&v).map(|f| f as f32)),
        T::Double => V::Double(float(&v)),
        T::Decimal(_) | T::Money(_) => V::Decimal(match v {
            V::Decimal(d) => d,
            V::Float(Some(f)) => f.to_string().parse().ok(),
            V::Double(Some(f)) => rust_decimal::Decimal::from_f64_retain(f)
                .map(|d| d.normalize())
                .or_else(|| f.to_string().parse().ok()),
            other => text(other).and_then(|s| s.trim().parse().ok()),
        }),
        T::Json | T::JsonBinary => V::Json(match v {
            V::Json(j) => j,
            other => text(other).map(|s| {
                Box::new(serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s)))
            }),
        }),
        T::Uuid => V::Uuid(match v {
            V::Uuid(u) => u,
            V::Bytes(Some(b)) => uuid::Uuid::from_slice(&b).ok(),
            other => text(other).and_then(|s| s.parse().ok()),
        }),
        T::DateTime | T::Timestamp => V::TimeDateTime(match v {
            V::TimeDateTime(d) => d,
            V::TimeDateTimeWithTimeZone(d) => d.map(|d| {
                let d = d.to_offset(UtcOffset::UTC);
                PrimitiveDateTime::new(d.date(), d.time())
            }),
            V::TimeDate(d) => d.map(|d| d.midnight()),
            other => text(other).and_then(|s| {
                parse_datetime(&s).map(|d| PrimitiveDateTime::new(d.date(), d.time()))
            }),
        }),
        T::TimestampWithTimeZone => V::TimeDateTimeWithTimeZone(match v {
            V::TimeDateTimeWithTimeZone(d) => d.map(|d| d.to_offset(UtcOffset::UTC)),
            V::TimeDateTime(d) => d.map(PrimitiveDateTime::assume_utc),
            other => text(other).and_then(|s| parse_datetime(&s)),
        }),
        T::Date => V::TimeDate(match v {
            V::TimeDate(d) => d,
            V::TimeDateTime(d) => d.map(|d| d.date()),
            V::TimeDateTimeWithTimeZone(d) => d.map(|d| d.to_offset(UtcOffset::UTC).date()),
            other => {
                text(other).and_then(|s| crate::convert::parse_date(s.get(..10).unwrap_or(&s)))
            }
        }),
        T::Time => V::TimeTime(match v {
            V::TimeTime(t) => t,
            V::TimeDateTime(d) => d.map(|d| d.time()),
            other => text(other).and_then(|s| crate::convert::parse_time(&s)),
        }),
        T::Binary(_) | T::VarBinary(_) | T::Blob => V::Bytes(match v {
            V::Bytes(b) => b,
            other => text(other).map(String::into_bytes),
        }),
        T::Char(_) | T::String(_) | T::Text | T::Enum { .. } => V::String(text(v)),
        _ => v,
    }
}

/// Whether a value is SQL `NULL`.
pub fn is_null(v: &SqlValue) -> bool {
    use SqlValue as V;
    match v {
        V::Bool(x) => x.is_none(),
        V::TinyInt(x) => x.is_none(),
        V::SmallInt(x) => x.is_none(),
        V::Int(x) => x.is_none(),
        V::BigInt(x) => x.is_none(),
        V::TinyUnsigned(x) => x.is_none(),
        V::SmallUnsigned(x) => x.is_none(),
        V::Unsigned(x) => x.is_none(),
        V::BigUnsigned(x) => x.is_none(),
        V::Float(x) => x.is_none(),
        V::Double(x) => x.is_none(),
        V::String(x) => x.is_none(),
        V::Char(x) => x.is_none(),
        V::Bytes(x) => x.is_none(),
        V::Json(x) => x.is_none(),
        V::TimeDate(x) => x.is_none(),
        V::TimeTime(x) => x.is_none(),
        V::TimeDateTime(x) => x.is_none(),
        V::TimeDateTimeWithTimeZone(x) => x.is_none(),
        V::Uuid(x) => x.is_none(),
        V::Decimal(x) => x.is_none(),
        #[cfg(feature = "chrono")]
        other if crate::dates::chrono_compat::is_null(other) == Some(true) => true,
        _ => false,
    }
}
