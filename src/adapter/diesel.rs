//! The Diesel adapter: statements run on an r2d2 pool of Diesel
//! connections (`SqliteConnection`, `PgConnection`, `MysqlConnection`).
//!
//! ```ignore
//! let pool = ormize::adapter::diesel::connect::<diesel::SqliteConnection>("app.db")?;
//! ```
//!
//! Diesel is synchronous: every statement runs on a `spawn_blocking` thread,
//! so a Tokio runtime is required. A transaction keeps its pooled connection
//! until it commits, rolls back or is dropped; dropping it uncommitted rolls
//! it back on the spot (a short blocking call). Nested transactions are
//! savepoints (Diesel's `AnsiTransactionManager`).
//!
//! Models come from gqlize [`crate::Definition`]s or from Diesel `table!`s
//! ([`model`]); they run through [`crate::table::TableEntity`].

use std::any::Any;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ::diesel::connection::TransactionManager;
use ::diesel::r2d2::{ConnectionManager, CustomizeConnection, PooledConnection, R2D2Connection};
use ::diesel::result::Error as DieselError;
use ::diesel::QueryResult;
use sea_query::Value as SqlValue;

use super::{coerce, Backend, BoxFut, ColumnSpec, Connection, ExecResult, Stmt, Transaction};
use crate::OrmError;

#[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
compile_error!("the diesel adapter needs one of the `sqlite`, `postgres` or `mysql` features");

mod describe;
pub use describe::{model, DieselColumn, DieselColumns, DieselType};

/// One result row: `(column name, value as the driver decoded it)`.
#[derive(Debug, Clone, Default)]
pub struct DynRow(pub Vec<(String, SqlValue)>);

/// A Diesel connection type ormize can drive.
pub trait DieselConn: ::diesel::Connection + R2D2Connection + Send + 'static {
    const BACKEND: Backend;
    /// Run a statement that returns rows.
    fn run_query(&mut self, stmt: Stmt) -> QueryResult<Vec<DynRow>>;
    /// Run a statement for its effect; rows affected.
    fn run_execute(&mut self, stmt: Stmt) -> QueryResult<usize>;
    /// The id the last `INSERT` generated (0 when the database has no such
    /// notion: Postgres uses `RETURNING`).
    fn last_insert_id(&mut self) -> QueryResult<u64>;
    /// Settings every new connection gets (SQLite turns foreign keys on, as
    /// sqlx does).
    fn on_connect(&mut self) -> QueryResult<()> {
        Ok(())
    }
}

fn diesel_err(e: DieselError) -> OrmError {
    let db = match &e {
        DieselError::DatabaseError(_, info) => Some(info.message().to_string()),
        _ => None,
    };
    super::db_error(&e.to_string(), db)
}

/// Blocking work on a `spawn_blocking` thread.
async fn blocking<T, F>(f: F) -> Result<T, OrmError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, OrmError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| OrmError::msg(format!("database task failed: {e}")))?
}

/// The requested columns of each row, by name, coerced to their types.
fn shape(rows: Vec<DynRow>, columns: &[ColumnSpec]) -> Vec<Vec<SqlValue>> {
    rows.into_iter()
        .map(|DynRow(mut fields)| {
            columns
                .iter()
                .map(|spec| {
                    let i = fields
                        .iter()
                        .position(|(n, _)| n == &spec.name)
                        .or_else(|| {
                            fields
                                .iter()
                                .position(|(n, _)| n.eq_ignore_ascii_case(&spec.name))
                        });
                    let v = match i {
                        Some(i) => std::mem::replace(&mut fields[i].1, SqlValue::String(None)),
                        None => SqlValue::String(None),
                    };
                    coerce(&spec.ty, v)
                })
                .collect()
        })
        .collect()
}

fn is_insert(sql: &str) -> bool {
    sql.trim_start()
        .get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case("insert"))
}

fn run_execute<C: DieselConn>(c: &mut C, stmt: Stmt) -> Result<ExecResult, OrmError> {
    let insert = is_insert(&stmt.sql);
    let n = c.run_execute(stmt).map_err(diesel_err)?;
    let last_insert_id = if insert && n > 0 && C::BACKEND != Backend::Postgres {
        c.last_insert_id().map_err(diesel_err)?
    } else {
        0
    };
    Ok(ExecResult {
        rows_affected: n as u64,
        last_insert_id,
    })
}

#[derive(Debug, Clone, Copy)]
struct OnConnect;

impl<C: DieselConn> CustomizeConnection<C, ::diesel::r2d2::Error> for OnConnect {
    fn on_acquire(&self, conn: &mut C) -> Result<(), ::diesel::r2d2::Error> {
        conn.on_connect().map_err(::diesel::r2d2::Error::QueryError)
    }
}

type R2d2Pool<C> = ::diesel::r2d2::Pool<ConnectionManager<C>>;
type Pooled<C> = PooledConnection<ConnectionManager<C>>;

/// A Diesel r2d2 pool as an ormize [`Connection`].
pub struct DieselPool<C: DieselConn> {
    pool: R2d2Pool<C>,
}

impl<C: DieselConn> Clone for DieselPool<C> {
    fn clone(&self) -> Self {
        DieselPool {
            pool: self.pool.clone(),
        }
    }
}

impl<C: DieselConn> DieselPool<C> {
    /// Wrap a pool you built. Give it [`DieselConn::on_connect`] yourself
    /// (SQLite foreign keys), or use [`connect`].
    pub fn new(pool: R2d2Pool<C>) -> Self {
        DieselPool { pool }
    }

    pub fn pool(&self) -> &R2d2Pool<C> {
        &self.pool
    }
}

/// An ormize [`super::Pool`] over a new Diesel r2d2 pool for `url`.
pub fn connect<C: DieselConn>(url: &str) -> Result<super::Pool, OrmError> {
    let pool = ::diesel::r2d2::Pool::builder()
        .connection_customizer(Box::new(OnConnect))
        .build(ConnectionManager::<C>::new(url))
        .map_err(|e| OrmError::msg(format!("cannot open a database pool: {e}")))?;
    Ok(Arc::new(DieselPool::new(pool)))
}

fn checkout<C: DieselConn>(pool: &R2d2Pool<C>) -> Result<Pooled<C>, OrmError> {
    pool.get()
        .map_err(|e| OrmError::msg(format!("cannot get a database connection: {e}")))
}

impl<C: DieselConn> Connection for DieselPool<C> {
    fn backend(&self) -> Backend {
        C::BACKEND
    }

    fn query<'a>(
        &'a self,
        stmt: Stmt,
        columns: &'a [ColumnSpec],
    ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let rows = blocking(move || {
                let mut c = checkout(&pool)?;
                c.run_query(stmt).map_err(diesel_err)
            })
            .await?;
            Ok(shape(rows, columns))
        })
    }

    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
        let pool = self.pool.clone();
        Box::pin(blocking(move || run_execute(&mut *checkout(&pool)?, stmt)))
    }

    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
        let pool = self.pool.clone();
        Box::pin(async move {
            let conn = blocking(move || {
                let mut c = checkout(&pool)?;
                C::TransactionManager::begin_transaction(&mut *c).map_err(diesel_err)?;
                Ok(c)
            })
            .await?;
            Ok(Box::new(DieselTxn::<C> {
                conn: Arc::new(Mutex::new(conn)),
                done: AtomicBool::new(false),
            }) as Box<dyn Transaction>)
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

/// An open Diesel transaction (or savepoint) on one pooled connection.
pub struct DieselTxn<C: DieselConn> {
    conn: Arc<Mutex<Pooled<C>>>,
    done: AtomicBool,
}

impl<C: DieselConn> DieselTxn<C> {
    /// Run `f` on the transaction's connection, on a blocking thread. The
    /// lock is taken and released there, never held across an `.await`.
    async fn with<T, F>(&self, f: F) -> Result<T, OrmError>
    where
        T: Send + 'static,
        F: FnOnce(&mut C) -> Result<T, OrmError> + Send + 'static,
    {
        if self.done.load(Ordering::SeqCst) {
            return Err(OrmError::msg("the transaction has already finished"));
        }
        let conn = self.conn.clone();
        blocking(move || {
            let mut g = conn
                .lock()
                .map_err(|_| OrmError::msg("the transaction's connection is poisoned"))?;
            f(&mut g)
        })
        .await
    }
}

impl<C: DieselConn> Connection for DieselTxn<C> {
    fn in_transaction(&self) -> bool {
        true
    }

    fn backend(&self) -> Backend {
        C::BACKEND
    }

    fn query<'a>(
        &'a self,
        stmt: Stmt,
        columns: &'a [ColumnSpec],
    ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>> {
        Box::pin(async move {
            let rows = self
                .with(move |c| c.run_query(stmt).map_err(diesel_err))
                .await?;
            Ok(shape(rows, columns))
        })
    }

    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
        Box::pin(self.with(move |c| run_execute(c, stmt)))
    }

    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
        Box::pin(async move {
            self.with(|c| C::TransactionManager::begin_transaction(c).map_err(diesel_err))
                .await?;
            Ok(Box::new(DieselTxn::<C> {
                conn: self.conn.clone(),
                done: AtomicBool::new(false),
            }) as Box<dyn Transaction>)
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

impl<C: DieselConn> Transaction for DieselTxn<C> {
    fn commit(&self) -> BoxFut<'_, Result<(), OrmError>> {
        Box::pin(async move {
            let r = self
                .with(|c| C::TransactionManager::commit_transaction(c).map_err(diesel_err))
                .await;
            self.done.store(true, Ordering::SeqCst);
            r
        })
    }

    fn rollback(&self) -> BoxFut<'_, Result<(), OrmError>> {
        Box::pin(async move {
            if self.done.load(Ordering::SeqCst) {
                return Ok(());
            }
            let r = self
                .with(|c| C::TransactionManager::rollback_transaction(c).map_err(diesel_err))
                .await;
            self.done.store(true, Ordering::SeqCst);
            r
        })
    }

    fn connection(&self) -> &dyn Connection {
        self
    }
}

impl<C: DieselConn> Drop for DieselTxn<C> {
    fn drop(&mut self) {
        if self.done.swap(true, Ordering::SeqCst) {
            return;
        }
        // synchronously, so the savepoint is gone before the enclosing
        // transaction runs its next statement
        if let Ok(mut g) = self.conn.lock() {
            if let Err(e) = C::TransactionManager::rollback_transaction(&mut *g) {
                tracing::warn!("rolling back a dropped transaction failed: {e}");
            }
        }
    }
}

/// The value conversions every backend shares, then `$extra` arms.
macro_rules! bind_value {
    ($q:ident, $v:expr, { $($extra:tt)* }) => {{
        use ::diesel::sql_types::*;
        use sea_query::Value as V;
        match $v {
            V::Bool(x) => $q.bind::<Nullable<Bool>, _>(x),
            V::TinyInt(x) => $q.bind::<Nullable<SmallInt>, _>(x.map(i16::from)),
            V::SmallInt(x) => $q.bind::<Nullable<SmallInt>, _>(x),
            V::Int(x) => $q.bind::<Nullable<Integer>, _>(x),
            V::BigInt(x) => $q.bind::<Nullable<BigInt>, _>(x),
            V::Float(x) => $q.bind::<Nullable<Float>, _>(x),
            V::Double(x) => $q.bind::<Nullable<Double>, _>(x),
            V::String(x) => $q.bind::<Nullable<Text>, _>(x),
            V::Char(x) => $q.bind::<Nullable<Text>, _>(x.map(String::from)),
            V::Bytes(x) => $q.bind::<Nullable<Binary>, _>(x),
            V::ChronoDate(x) => $q.bind::<Nullable<Date>, _>(x),
            V::ChronoTime(x) => $q.bind::<Nullable<Time>, _>(x),
            $($extra)*
            other => {
                let s = if super::super::is_null(&other) {
                    None
                } else {
                    crate::convert::from_db_value(other).as_str().map(str::to_string)
                };
                $q.bind::<Nullable<Text>, _>(s)
            }
        }
    }};
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn decimal_to_big(d: rust_decimal::Decimal) -> bigdecimal::BigDecimal {
    d.to_string().parse().unwrap_or_default()
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
fn big_to_value(b: bigdecimal::BigDecimal) -> SqlValue {
    let s = b.to_plain_string();
    match s.parse::<rust_decimal::Decimal>() {
        Ok(d) => SqlValue::Decimal(Some(d)),
        Err(_) => SqlValue::String(Some(s)),
    }
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use ::diesel::deserialize::{self, FromSql, QueryableByName};
    use ::diesel::query_builder::{BoxedSqlQuery, SqlQuery};
    use ::diesel::row::{Field, NamedRow, Row};
    use ::diesel::sql_types as st;
    use ::diesel::sqlite::{Sqlite, SqliteConnection, SqliteType, SqliteValue};
    use ::diesel::{sql_query, QueryResult, RunQueryDsl};
    use sea_query::Value as V;

    use super::{Backend, DieselConn, DynRow, Stmt};

    type Q = BoxedSqlQuery<'static, Sqlite, SqlQuery>;

    fn bind(q: Q, v: V) -> Q {
        bind_value!(q, v, {
            V::TinyUnsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(i64::from)),
            V::SmallUnsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(i64::from)),
            V::Unsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(i64::from)),
            V::BigUnsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(|x| x as i64)),
            V::ChronoDateTime(x) => q.bind::<Nullable<Timestamp>, _>(x),
            V::ChronoDateTimeUtc(x) => q.bind::<Nullable<TimestamptzSqlite>, _>(x),
            V::ChronoDateTimeWithTimeZone(x) => {
                q.bind::<Nullable<TimestamptzSqlite>, _>(x.map(|d| d.to_utc()))
            }
            V::ChronoDateTimeLocal(x) => {
                q.bind::<Nullable<TimestamptzSqlite>, _>(x.map(|d| d.to_utc()))
            }
            V::Json(x) => q.bind::<Nullable<Text>, _>(x.map(|j| j.to_string())),
            V::Uuid(x) => q.bind::<Nullable<Text>, _>(x.map(|u| u.to_string())),
            V::Decimal(x) => q.bind::<Nullable<Text>, _>(x.map(|d| d.to_string())),
        })
    }

    fn boxed(stmt: Stmt) -> Q {
        stmt.values
            .into_iter()
            .fold(sql_query(stmt.sql).into_boxed::<Sqlite>(), bind)
    }

    fn value(raw: SqliteValue<'_, '_, '_>) -> deserialize::Result<V> {
        Ok(match raw.value_type() {
            None => V::String(None),
            Some(SqliteType::Text) => {
                V::String(Some(<String as FromSql<st::Text, Sqlite>>::from_sql(raw)?))
            }
            Some(SqliteType::Binary) => V::Bytes(Some(
                <Vec<u8> as FromSql<st::Binary, Sqlite>>::from_sql(raw)?,
            )),
            Some(SqliteType::Float | SqliteType::Double) => {
                V::Double(Some(<f64 as FromSql<st::Double, Sqlite>>::from_sql(raw)?))
            }
            Some(_) => V::BigInt(Some(<i64 as FromSql<st::BigInt, Sqlite>>::from_sql(raw)?)),
        })
    }

    impl QueryableByName<Sqlite> for DynRow {
        fn build<'a>(row: &impl NamedRow<'a, Sqlite>) -> deserialize::Result<Self> {
            let mut out = Vec::with_capacity(Row::field_count(row));
            for i in 0..Row::field_count(row) {
                let Some(f) = Row::get(row, i) else { continue };
                let name = f.field_name().unwrap_or_default().to_string();
                let v = match f.value() {
                    None => V::String(None),
                    Some(raw) => value(raw)?,
                };
                out.push((name, v));
            }
            Ok(DynRow(out))
        }
    }

    impl DieselConn for SqliteConnection {
        const BACKEND: Backend = Backend::Sqlite;

        fn run_query(&mut self, stmt: Stmt) -> QueryResult<Vec<DynRow>> {
            boxed(stmt).load(self)
        }

        fn run_execute(&mut self, stmt: Stmt) -> QueryResult<usize> {
            boxed(stmt).execute(self)
        }

        fn last_insert_id(&mut self) -> QueryResult<u64> {
            let rows: Vec<DynRow> = sql_query("SELECT last_insert_rowid() AS id").load(self)?;
            Ok(first_u64(rows))
        }

        fn on_connect(&mut self) -> QueryResult<()> {
            sql_query("PRAGMA foreign_keys = ON").execute(self)?;
            sql_query("PRAGMA busy_timeout = 5000").execute(self)?;
            Ok(())
        }
    }

    fn first_u64(rows: Vec<DynRow>) -> u64 {
        match rows.into_iter().next().and_then(|r| r.0.into_iter().next()) {
            Some((_, V::BigInt(Some(n)))) => n.max(0) as u64,
            Some((_, V::BigUnsigned(Some(n)))) => n,
            _ => 0,
        }
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    use ::diesel::deserialize::{self, FromSql, QueryableByName};
    use ::diesel::pg::{Pg, PgConnection, PgValue};
    use ::diesel::query_builder::{BoxedSqlQuery, SqlQuery};
    use ::diesel::row::{Field, NamedRow, Row};
    use ::diesel::sql_types as st;
    use ::diesel::{sql_query, QueryResult, RunQueryDsl};
    use sea_query::Value as V;

    use super::{big_to_value, decimal_to_big, Backend, DieselConn, DynRow, Stmt};

    type Q = BoxedSqlQuery<'static, Pg, SqlQuery>;

    fn bind(q: Q, v: V) -> Q {
        bind_value!(q, v, {
            V::TinyUnsigned(x) => q.bind::<Nullable<SmallInt>, _>(x.map(i16::from)),
            V::SmallUnsigned(x) => q.bind::<Nullable<Integer>, _>(x.map(i32::from)),
            V::Unsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(i64::from)),
            V::BigUnsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(|x| x as i64)),
            V::ChronoDateTime(x) => q.bind::<Nullable<Timestamp>, _>(x),
            V::ChronoDateTimeUtc(x) => q.bind::<Nullable<Timestamptz>, _>(x),
            V::ChronoDateTimeWithTimeZone(x) => {
                q.bind::<Nullable<Timestamptz>, _>(x.map(|d| d.to_utc()))
            }
            V::ChronoDateTimeLocal(x) => q.bind::<Nullable<Timestamptz>, _>(x.map(|d| d.to_utc())),
            V::Json(x) => q.bind::<Nullable<Jsonb>, _>(x.map(|j| *j)),
            V::Uuid(x) => q.bind::<Nullable<Uuid>, _>(x),
            V::Decimal(x) => q.bind::<Nullable<Numeric>, _>(x.map(decimal_to_big)),
        })
    }

    fn boxed(stmt: Stmt) -> Q {
        stmt.values
            .into_iter()
            .fold(sql_query(stmt.sql).into_boxed::<Pg>(), bind)
    }

    fn value(raw: PgValue<'_>) -> deserialize::Result<V> {
        Ok(match raw.get_oid().get() {
            16 => V::Bool(Some(<bool as FromSql<st::Bool, Pg>>::from_sql(raw)?)),
            17 => V::Bytes(Some(<Vec<u8> as FromSql<st::Binary, Pg>>::from_sql(raw)?)),
            20 => V::BigInt(Some(<i64 as FromSql<st::BigInt, Pg>>::from_sql(raw)?)),
            21 => V::SmallInt(Some(<i16 as FromSql<st::SmallInt, Pg>>::from_sql(raw)?)),
            23 => V::Int(Some(<i32 as FromSql<st::Integer, Pg>>::from_sql(raw)?)),
            700 => V::Float(Some(<f32 as FromSql<st::Float, Pg>>::from_sql(raw)?)),
            701 => V::Double(Some(<f64 as FromSql<st::Double, Pg>>::from_sql(raw)?)),
            1700 => {
                big_to_value(<bigdecimal::BigDecimal as FromSql<st::Numeric, Pg>>::from_sql(raw)?)
            }
            114 => V::Json(Some(Box::new(<serde_json::Value as FromSql<
                st::Json,
                Pg,
            >>::from_sql(raw)?))),
            3802 => V::Json(Some(Box::new(<serde_json::Value as FromSql<
                st::Jsonb,
                Pg,
            >>::from_sql(raw)?))),
            2950 => V::Uuid(Some(<uuid::Uuid as FromSql<st::Uuid, Pg>>::from_sql(raw)?)),
            1082 => V::ChronoDate(Some(
                <chrono::NaiveDate as FromSql<st::Date, Pg>>::from_sql(raw)?,
            )),
            1083 => V::ChronoTime(Some(
                <chrono::NaiveTime as FromSql<st::Time, Pg>>::from_sql(raw)?,
            )),
            1114 => V::ChronoDateTime(Some(<chrono::NaiveDateTime as FromSql<
                st::Timestamp,
                Pg,
            >>::from_sql(raw)?)),
            1184 => V::ChronoDateTimeUtc(Some(<chrono::DateTime<chrono::Utc> as FromSql<
                st::Timestamptz,
                Pg,
            >>::from_sql(raw)?)),
            // text, varchar, char, name, enums, ...: their text
            _ => V::String(Some(String::from_utf8_lossy(raw.as_bytes()).into_owned())),
        })
    }

    impl QueryableByName<Pg> for DynRow {
        fn build<'a>(row: &impl NamedRow<'a, Pg>) -> deserialize::Result<Self> {
            let mut out = Vec::with_capacity(Row::field_count(row));
            for i in 0..Row::field_count(row) {
                let Some(f) = Row::get(row, i) else { continue };
                let name = f.field_name().unwrap_or_default().to_string();
                let v = match f.value() {
                    None => V::String(None),
                    Some(raw) => value(raw)?,
                };
                out.push((name, v));
            }
            Ok(DynRow(out))
        }
    }

    impl DieselConn for PgConnection {
        const BACKEND: Backend = Backend::Postgres;

        fn run_query(&mut self, stmt: Stmt) -> QueryResult<Vec<DynRow>> {
            boxed(stmt).load(self)
        }

        fn run_execute(&mut self, stmt: Stmt) -> QueryResult<usize> {
            boxed(stmt).execute(self)
        }

        fn last_insert_id(&mut self) -> QueryResult<u64> {
            Ok(0)
        }
    }
}

#[cfg(feature = "mysql")]
mod mysql {
    use ::diesel::deserialize::{self, FromSql, QueryableByName};
    use ::diesel::mysql::{Mysql, MysqlConnection, MysqlType, MysqlValue};
    use ::diesel::query_builder::{BoxedSqlQuery, SqlQuery};
    use ::diesel::row::{Field, NamedRow, Row};
    use ::diesel::sql_types as st;
    use ::diesel::{sql_query, QueryResult, RunQueryDsl};
    use sea_query::Value as V;

    use super::{big_to_value, decimal_to_big, Backend, DieselConn, DynRow, Stmt};

    type Q = BoxedSqlQuery<'static, Mysql, SqlQuery>;

    fn bind(q: Q, v: V) -> Q {
        bind_value!(q, v, {
            V::TinyUnsigned(x) => q.bind::<Nullable<Unsigned<TinyInt>>, _>(x),
            V::SmallUnsigned(x) => q.bind::<Nullable<Unsigned<SmallInt>>, _>(x),
            V::Unsigned(x) => q.bind::<Nullable<Unsigned<Integer>>, _>(x),
            V::BigUnsigned(x) => q.bind::<Nullable<Unsigned<BigInt>>, _>(x),
            V::ChronoDateTime(x) => q.bind::<Nullable<Datetime>, _>(x),
            V::ChronoDateTimeUtc(x) => q.bind::<Nullable<Datetime>, _>(x.map(|d| d.naive_utc())),
            V::ChronoDateTimeWithTimeZone(x) => {
                q.bind::<Nullable<Datetime>, _>(x.map(|d| d.naive_utc()))
            }
            V::ChronoDateTimeLocal(x) => q.bind::<Nullable<Datetime>, _>(x.map(|d| d.naive_utc())),
            V::Json(x) => q.bind::<Nullable<Text>, _>(x.map(|j| j.to_string())),
            V::Uuid(x) => q.bind::<Nullable<Text>, _>(x.map(|u| u.to_string())),
            V::Decimal(x) => q.bind::<Nullable<Numeric>, _>(x.map(decimal_to_big)),
        })
    }

    fn boxed(stmt: Stmt) -> Q {
        stmt.values
            .into_iter()
            .fold(sql_query(stmt.sql).into_boxed::<Mysql>(), bind)
    }

    fn text(raw: &MysqlValue<'_>) -> String {
        String::from_utf8_lossy(raw.as_bytes()).into_owned()
    }

    fn value(raw: MysqlValue<'_>) -> deserialize::Result<V> {
        Ok(match raw.value_type() {
            MysqlType::Tiny => {
                V::TinyInt(Some(<i8 as FromSql<st::TinyInt, Mysql>>::from_sql(raw)?))
            }
            MysqlType::UnsignedTiny => V::TinyUnsigned(Some(<u8 as FromSql<
                st::Unsigned<st::TinyInt>,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::Short => {
                V::SmallInt(Some(<i16 as FromSql<st::SmallInt, Mysql>>::from_sql(raw)?))
            }
            MysqlType::UnsignedShort => V::SmallUnsigned(Some(<u16 as FromSql<
                st::Unsigned<st::SmallInt>,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::Long => V::Int(Some(<i32 as FromSql<st::Integer, Mysql>>::from_sql(raw)?)),
            MysqlType::UnsignedLong => V::Unsigned(Some(<u32 as FromSql<
                st::Unsigned<st::Integer>,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::LongLong => {
                V::BigInt(Some(<i64 as FromSql<st::BigInt, Mysql>>::from_sql(raw)?))
            }
            MysqlType::UnsignedLongLong => V::BigUnsigned(Some(<u64 as FromSql<
                st::Unsigned<st::BigInt>,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::Float => V::Float(Some(<f32 as FromSql<st::Float, Mysql>>::from_sql(raw)?)),
            MysqlType::Double => {
                V::Double(Some(<f64 as FromSql<st::Double, Mysql>>::from_sql(raw)?))
            }
            MysqlType::Numeric => big_to_value(<bigdecimal::BigDecimal as FromSql<
                st::Numeric,
                Mysql,
            >>::from_sql(raw)?),
            MysqlType::Date => V::ChronoDate(Some(<chrono::NaiveDate as FromSql<
                st::Date,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::Time => V::ChronoTime(Some(<chrono::NaiveTime as FromSql<
                st::Time,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::DateTime => V::ChronoDateTime(Some(<chrono::NaiveDateTime as FromSql<
                st::Datetime,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::Timestamp => V::ChronoDateTime(Some(<chrono::NaiveDateTime as FromSql<
                st::Timestamp,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::Blob | MysqlType::Bit => V::Bytes(Some(raw.as_bytes().to_vec())),
            #[allow(unreachable_patterns)]
            _ => V::String(Some(text(&raw))),
        })
    }

    impl QueryableByName<Mysql> for DynRow {
        fn build<'a>(row: &impl NamedRow<'a, Mysql>) -> deserialize::Result<Self> {
            let mut out = Vec::with_capacity(Row::field_count(row));
            for i in 0..Row::field_count(row) {
                let Some(f) = Row::get(row, i) else { continue };
                let name = f.field_name().unwrap_or_default().to_string();
                let v = match f.value() {
                    None => V::String(None),
                    Some(raw) => value(raw)?,
                };
                out.push((name, v));
            }
            Ok(DynRow(out))
        }
    }

    impl DieselConn for MysqlConnection {
        const BACKEND: Backend = Backend::MySql;

        fn run_query(&mut self, stmt: Stmt) -> QueryResult<Vec<DynRow>> {
            boxed(stmt).load(self)
        }

        fn run_execute(&mut self, stmt: Stmt) -> QueryResult<usize> {
            boxed(stmt).execute(self)
        }

        fn last_insert_id(&mut self) -> QueryResult<u64> {
            let rows: Vec<DynRow> = sql_query("SELECT LAST_INSERT_ID() AS id").load(self)?;
            Ok(
                match rows.into_iter().next().and_then(|r| r.0.into_iter().next()) {
                    Some((_, V::BigUnsigned(Some(n)))) => n,
                    Some((_, V::BigInt(Some(n)))) => n.max(0) as u64,
                    _ => 0,
                },
            )
        }
    }
}
