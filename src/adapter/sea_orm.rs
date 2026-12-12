//! The SeaORM adapter: statements run on a SeaORM `DatabaseConnection`.
//!
//! ```ignore
//! let pool = ormize::adapter::sea_orm::pool(sea_orm::Database::connect(url).await?);
//! ```
//!
//! Models described from SeaORM entities ([`crate::entity::model`]) run
//! through the entity's own query API on this adapter ([`SeaRef`]); other
//! models run as plain statements.
//!
//! Behind a Postgres pooler in transaction mode without prepared statement
//! support (feature `postgres`), connect with
//! `connect_for_transaction_pooling` (or apply `transaction_pooling_options`
//! to your `ConnectOptions` and wrap the
//! pool in [`super::transaction_pooling`]); see [`super::pooling`].

use std::any::Any;
use std::sync::Arc;

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, QueryResult,
    Statement, TransactionTrait,
};
use sea_query::{ColumnType, Value as SqlValue};
use tokio::sync::{RwLock, RwLockReadGuard};

use super::{coerce, Backend, BoxFut, ColumnSpec, Connection, Db, ExecResult, Stmt, Transaction};
use crate::OrmError;

/// A SeaORM connection (pool) as an ormize [`Connection`].
#[derive(Clone)]
pub struct SeaOrm(pub DatabaseConnection);

/// An ormize [`super::Pool`] over a SeaORM connection.
pub fn pool(conn: DatabaseConnection) -> super::Pool {
    Arc::new(SeaOrm(conn))
}

/// `PgConnectOptions` for a pooler in transaction mode without prepared
/// statement support: sqlx's statement cache off
/// (`statement_cache_capacity(0)`, so no named statement outlives its
/// transaction), and no `extra_float_digits` startup parameter, which
/// PgBouncer refuses unless it is in its `ignore_startup_parameters`
/// (Postgres 12 and later already send floats at full precision).
///
/// For composing with your own `ConnectOptions::map_sqlx_postgres_opts`
/// function; [`transaction_pooling_options`] sets it alone.
#[cfg(feature = "postgres")]
pub fn transaction_pooling_pg_options(
    o: sea_orm::sqlx::postgres::PgConnectOptions,
) -> sea_orm::sqlx::postgres::PgConnectOptions {
    o.statement_cache_capacity(0).extra_float_digits(None)
}

/// Set `opts` up for a pooler in transaction mode without prepared statement
/// support ([`transaction_pooling_pg_options`]). This replaces any
/// `map_sqlx_postgres_opts` function set before; call that yourself with
/// [`transaction_pooling_pg_options`] composed in to keep one. Wrap the pool
/// in [`super::transaction_pooling`] too, or use
/// [`connect_for_transaction_pooling`].
///
/// Avoid `ConnectOptions::set_schema_search_path` (a session `SET` run once
/// per client connection, which other server connections never see; ormize
/// names `schema.table` itself) and `ConnectOptions::statement_timeout` (a
/// startup `options` parameter PgBouncer refuses; set it on the role or
/// database instead).
#[cfg(feature = "postgres")]
pub fn transaction_pooling_options(
    opts: &mut sea_orm::ConnectOptions,
) -> &mut sea_orm::ConnectOptions {
    opts.map_sqlx_postgres_opts(transaction_pooling_pg_options)
}

/// Connect for a pooler in transaction mode without prepared statement
/// support: `opts` with [`transaction_pooling_options`], the pool wrapped in
/// [`super::transaction_pooling`].
#[cfg(feature = "postgres")]
pub async fn connect_for_transaction_pooling(
    opts: impl Into<sea_orm::ConnectOptions>,
) -> Result<super::Pool, OrmError> {
    let mut opts = opts.into();
    transaction_pooling_options(&mut opts);
    let conn = sea_orm::Database::connect(opts).await?;
    Ok(super::transaction_pooling(pool(conn)))
}

impl From<DbBackend> for Backend {
    fn from(b: DbBackend) -> Self {
        match b {
            DbBackend::Postgres => Backend::Postgres,
            DbBackend::MySql => Backend::MySql,
            _ => Backend::Sqlite,
        }
    }
}

impl From<Backend> for DbBackend {
    fn from(b: Backend) -> Self {
        match b {
            Backend::Postgres => DbBackend::Postgres,
            Backend::MySql => DbBackend::MySql,
            Backend::Sqlite => DbBackend::Sqlite,
        }
    }
}

impl From<DbErr> for OrmError {
    fn from(e: DbErr) -> Self {
        super::db_error(&e.to_string(), database_message(&e))
    }
}

/// The message the database itself sent, without SeaORM's wrapping.
fn database_message(e: &DbErr) -> Option<String> {
    let runtime = match e {
        DbErr::Query(r) | DbErr::Exec(r) | DbErr::Conn(r) => r,
        _ => return None,
    };
    match runtime {
        sea_orm::RuntimeErr::SqlxError(s) => s.as_database_error().map(|d| d.message().to_string()),
        _ => None,
    }
}

/// The statement for SeaORM. On SQLite a date or time is bound as the
/// text sqlx wrote for its chrono value ([`crate::dates::sqlite_text`]), so
/// what is stored, and compared, is what it always was.
fn statement(backend: Backend, s: Stmt) -> Statement {
    let values = s.values.into_iter().map(crate::dates::canonical);
    let values: Vec<SqlValue> = if backend == Backend::Sqlite {
        values
            .map(
                |v| match crate::dates::sqlite_text(&v, crate::dates::SqliteStamp::Rfc3339) {
                    Some(text) => SqlValue::String(text),
                    None => v,
                },
            )
            .collect()
    } else {
        values.collect()
    };
    Statement::from_sql_and_values(DbBackend::from(backend), s.sql, values)
}

/// One column of a result row, decoded as `spec.ty`. A type the driver
/// cannot decode directly (a DECIMAL on SQLite, ...) is read loosely and
/// coerced.
fn decode(row: &QueryResult, spec: &ColumnSpec) -> Result<SqlValue, DbErr> {
    use ColumnType as T;
    use SqlValue as V;
    let c = spec.name.as_str();
    let typed: Result<SqlValue, DbErr> = (|| {
        Ok(match &spec.ty {
            T::Boolean => V::Bool(row.try_get("", c)?),
            T::TinyInteger | T::SmallInteger => V::SmallInt(row.try_get("", c)?),
            T::Integer => V::Int(row.try_get("", c)?),
            T::BigInteger => V::BigInt(row.try_get("", c)?),
            T::TinyUnsigned | T::SmallUnsigned | T::Unsigned => V::Unsigned(row.try_get("", c)?),
            T::BigUnsigned => V::BigUnsigned(row.try_get("", c)?),
            T::Float => V::Float(row.try_get("", c)?),
            T::Double => V::Double(row.try_get("", c)?),
            T::Decimal(_) | T::Money(_) => V::Decimal(row.try_get("", c)?),
            T::Json | T::JsonBinary => V::Json(
                row.try_get::<Option<serde_json::Value>>("", c)?
                    .map(Box::new),
            ),
            T::Uuid => V::Uuid(row.try_get("", c)?),
            T::DateTime | T::Timestamp => V::TimeDateTime(row.try_get("", c)?),
            T::TimestampWithTimeZone => V::TimeDateTimeWithTimeZone(row.try_get("", c)?),
            T::Date => V::TimeDate(row.try_get("", c)?),
            T::Time => V::TimeTime(row.try_get("", c)?),
            T::Binary(_) | T::VarBinary(_) | T::Blob => V::Bytes(row.try_get("", c)?),
            _ => V::String(row.try_get("", c)?),
        })
    })();
    let loose = match typed {
        Ok(v) => v,
        Err(e) => {
            if let Ok(i) = row.try_get::<Option<i64>>("", c) {
                V::BigInt(i)
            } else if let Ok(i) = row.try_get::<Option<i32>>("", c) {
                V::Int(i)
            } else if let Ok(i) = row.try_get::<Option<i16>>("", c) {
                V::SmallInt(i)
            } else if let Ok(b) = row.try_get::<Option<bool>>("", c) {
                V::Bool(b)
            } else if let Ok(d) = row.try_get::<Option<rust_decimal::Decimal>>("", c) {
                V::Decimal(d)
            } else if let Ok(f) = row.try_get::<Option<f64>>("", c) {
                V::Double(f)
            } else if let Ok(f) = row.try_get::<Option<f32>>("", c) {
                V::Float(f)
            } else if let Ok(s) = row.try_get::<Option<String>>("", c) {
                V::String(s)
            } else if let Ok(b) = row.try_get::<Option<Vec<u8>>>("", c) {
                V::Bytes(b)
            } else {
                return Err(e);
            }
        }
    };
    Ok(coerce(&spec.ty, loose))
}

fn decode_rows(
    rows: Vec<QueryResult>,
    columns: &[ColumnSpec],
) -> Result<Vec<Vec<SqlValue>>, OrmError> {
    rows.iter()
        .map(|r| {
            columns
                .iter()
                .map(|c| decode(r, c).map_err(OrmError::from))
                .collect()
        })
        .collect()
}

async fn query_on<C: ConnectionTrait>(
    c: &C,
    stmt: Stmt,
    columns: &[ColumnSpec],
) -> Result<Vec<Vec<SqlValue>>, OrmError> {
    let backend = Backend::from(c.get_database_backend());
    let rows = c.query_all_raw(statement(backend, stmt)).await?;
    decode_rows(rows, columns)
}

async fn execute_on<C: ConnectionTrait>(c: &C, stmt: Stmt) -> Result<ExecResult, OrmError> {
    let backend = Backend::from(c.get_database_backend());
    let r = c.execute_raw(statement(backend, stmt)).await?;
    Ok(ExecResult {
        rows_affected: r.rows_affected(),
        last_insert_id: if backend == Backend::Postgres {
            0
        } else {
            r.last_insert_id()
        },
    })
}

impl Connection for SeaOrm {
    fn backend(&self) -> Backend {
        self.0.get_database_backend().into()
    }

    fn query<'a>(
        &'a self,
        stmt: Stmt,
        columns: &'a [ColumnSpec],
    ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>> {
        Box::pin(query_on(&self.0, stmt, columns))
    }

    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
        Box::pin(execute_on(&self.0, stmt))
    }

    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
        Box::pin(async move {
            let t = self.0.begin().await?;
            Ok(Box::new(SeaOrmTxn::new(t)) as Box<dyn Transaction>)
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn for_reads(&self) -> &dyn Connection {
        self
    }

    fn for_writes(&self) -> &dyn Connection {
        self
    }
}

/// A SeaORM transaction as an ormize [`Transaction`]. SeaORM rolls it back
/// when it is dropped uncommitted.
pub struct SeaOrmTxn {
    backend: Backend,
    inner: RwLock<Option<DatabaseTransaction>>,
}

impl SeaOrmTxn {
    pub fn new(t: DatabaseTransaction) -> Self {
        SeaOrmTxn {
            backend: t.get_database_backend().into(),
            inner: RwLock::new(Some(t)),
        }
    }

    async fn open(&self) -> Result<RwLockReadGuard<'_, Option<DatabaseTransaction>>, OrmError> {
        let g = self.inner.read().await;
        if g.is_none() {
            return Err(OrmError::msg("the transaction has already finished"));
        }
        Ok(g)
    }
}

impl Connection for SeaOrmTxn {
    fn in_transaction(&self) -> bool {
        true
    }

    fn backend(&self) -> Backend {
        self.backend
    }

    fn query<'a>(
        &'a self,
        stmt: Stmt,
        columns: &'a [ColumnSpec],
    ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>> {
        Box::pin(async move {
            let g = self.open().await?;
            query_on(g.as_ref().expect("open"), stmt, columns).await
        })
    }

    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
        Box::pin(async move {
            let g = self.open().await?;
            execute_on(g.as_ref().expect("open"), stmt).await
        })
    }

    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
        Box::pin(async move {
            let g = self.open().await?;
            let t = g.as_ref().expect("open").begin().await?;
            Ok(Box::new(SeaOrmTxn::new(t)) as Box<dyn Transaction>)
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn for_reads(&self) -> &dyn Connection {
        self
    }

    fn for_writes(&self) -> &dyn Connection {
        self
    }
}

impl Transaction for SeaOrmTxn {
    fn commit(&self) -> BoxFut<'_, Result<(), OrmError>> {
        Box::pin(async move {
            match self.inner.write().await.take() {
                Some(t) => Ok(t.commit().await?),
                None => Err(OrmError::msg("the transaction has already finished")),
            }
        })
    }

    fn rollback(&self) -> BoxFut<'_, Result<(), OrmError>> {
        Box::pin(async move {
            match self.inner.write().await.take() {
                Some(t) => Ok(t.rollback().await?),
                None => Ok(()),
            }
        })
    }

    fn connection(&self) -> &dyn Connection {
        self
    }
}

/// A [`Db`] as SeaORM sees it, for running a SeaORM entity's own queries.
/// Call [`SeaRef::finish`] once the queries succeeded.
pub enum SeaRef<'a> {
    Conn(&'a DatabaseConnection),
    Txn(RwLockReadGuard<'a, Option<DatabaseTransaction>>),
    /// A transaction of its own, for a pool behind
    /// [`super::TransactionPooling`]: committed by [`SeaRef::finish`], rolled
    /// back when dropped.
    Own(DatabaseTransaction),
}

/// The SeaORM connection behind `db`, through a
/// [`super::TransactionPooling`] wrapper.
fn sea_orm_pool(db: Db<'_>) -> Option<(&SeaOrm, bool)> {
    let any = db.as_any();
    if let Some(c) = any.downcast_ref::<SeaOrm>() {
        return Some((c, false));
    }
    let p = any.downcast_ref::<super::TransactionPooling>()?;
    p.inner()
        .as_any()
        .downcast_ref::<SeaOrm>()
        .map(|c| (c, true))
}

/// Whether `db` is a SeaORM connection or transaction.
pub fn is_sea_orm(db: Db<'_>) -> bool {
    db.as_any().is::<SeaOrmTxn>() || sea_orm_pool(db).is_some()
}

impl<'a> SeaRef<'a> {
    /// The SeaORM side of `db`; an error when `db` belongs to another
    /// adapter.
    pub async fn of(db: Db<'a>) -> Result<SeaRef<'a>, OrmError> {
        if let Some((c, own)) = sea_orm_pool(db) {
            return Ok(if own {
                SeaRef::Own(c.0.begin().await?)
            } else {
                SeaRef::Conn(&c.0)
            });
        }
        if let Some(t) = db.as_any().downcast_ref::<SeaOrmTxn>() {
            return Ok(SeaRef::Txn(t.open().await?));
        }
        Err(OrmError::msg(
            "a model described from a SeaORM entity needs the SeaORM adapter",
        ))
    }

    /// Done: commits a transaction of its own ([`SeaRef::Own`]).
    pub async fn finish(self) -> Result<(), OrmError> {
        match self {
            SeaRef::Own(t) => Ok(t.commit().await?),
            _ => Ok(()),
        }
    }
}

/// Run `$body` with `$c` bound to the SeaORM connection or transaction
/// behind a [`SeaRef`].
#[macro_export]
#[doc(hidden)]
macro_rules! with_sea {
    ($r:expr, |$c:ident| $body:expr) => {
        match &$r {
            $crate::adapter::sea_orm::SeaRef::Conn(conn) => {
                let $c = *conn;
                $body
            }
            $crate::adapter::sea_orm::SeaRef::Txn(g) => {
                let $c = g.as_ref().expect("open");
                $body
            }
            $crate::adapter::sea_orm::SeaRef::Own(t) => {
                let $c = t;
                $body
            }
        }
    };
}
