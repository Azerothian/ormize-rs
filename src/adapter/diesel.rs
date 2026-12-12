//! The Diesel adapter: statements run natively async through `diesel-async`
//! on a `deadpool` pool (`AsyncPgConnection`, `AsyncMysqlConnection`, or
//! `AsyncSqliteConnection` via `SyncConnectionWrapper<SqliteConnection>`).
//!
//! ```ignore
//! let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(url).await?;
//! ```
//!
//! Postgres and MySQL run natively async on Tokio without blocking threads;
//! SQLite uses `diesel-async`'s `SyncConnectionWrapper` around
//! `diesel::SqliteConnection`. A transaction keeps its pooled connection until
//! it commits, rolls back or is dropped. Nested transactions are savepoints
//! (Diesel's `AnsiTransactionManager`). Dropping an uncommitted savepoint
//! records a pending rollback that runs before the enclosing transaction's
//! next operation; dropping an uncommitted top-level transaction rolls it back
//! asynchronously before returning the connection to the pool (or closes it if
//! no Tokio runtime is active).
//!
//! Models come from gqlize [`crate::Definition`]s or from Diesel `table!`s
//! ([`model`]); they run through [`crate::table::TableEntity`].

use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use ::diesel::result::Error as DieselError;
use ::diesel::QueryResult;
use ::diesel_async::pooled_connection::deadpool::{Object as Pooled, Pool as AsyncPool};
use ::diesel_async::pooled_connection::{
    AsyncDieselConnectionManager, ManagerConfig, PoolableConnection,
};
use ::diesel_async::TransactionManager;
use sea_query::Value as SqlValue;
use tokio::sync::Mutex;

use super::{coerce, Backend, BoxFut, ColumnSpec, Connection, ExecResult, Stmt, Transaction};
use crate::OrmError;

#[cfg(not(any(feature = "sqlite", feature = "postgres", feature = "mysql")))]
compile_error!("the diesel adapter needs one of the `sqlite`, `postgres` or `mysql` features");

mod describe;
pub use describe::{model, DieselColumn, DieselColumns, DieselType};

#[cfg(feature = "mysql")]
pub use ::diesel_async::AsyncMysqlConnection;
#[cfg(feature = "postgres")]
pub use ::diesel_async::AsyncPgConnection;
#[cfg(feature = "sqlite")]
pub type AsyncSqliteConnection =
    ::diesel_async::sync_connection_wrapper::SyncConnectionWrapper<::diesel::SqliteConnection>;

/// One result row: `(column name, value as the driver decoded it)`.
#[derive(Debug, Clone, Default)]
pub struct DynRow(pub Vec<(String, SqlValue)>);

/// A `diesel-async` connection type ormize can drive.
pub trait DieselConn: PoolableConnection + Send + 'static
where
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, Self, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<Self::Backend>,
{
    const BACKEND: Backend;
    /// Run a statement that returns rows.
    fn run_query(&mut self, stmt: Stmt) -> BoxFut<'_, QueryResult<Vec<DynRow>>>;
    /// Run a statement for its effect; rows affected.
    fn run_execute(&mut self, stmt: Stmt) -> BoxFut<'_, QueryResult<usize>>;
    /// The id the last `INSERT` generated (0 when the database has no such
    /// notion: Postgres uses `RETURNING`).
    fn last_insert_id(&mut self) -> BoxFut<'_, QueryResult<u64>>;
    /// Settings every new connection gets (SQLite turns foreign keys on, as
    /// sqlx does).
    fn on_connect(&mut self) -> BoxFut<'_, QueryResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// A [`DieselConn`] that can run behind a Postgres pooler in transaction
/// mode without prepared statement support ([`connect_for_transaction_pooling`],
/// [`super::pooling`]). SQLite and MySQL connections always are;
/// `AsyncPgConnection` with the feature `diesel-postgres-pooling`, which
/// opens the connection with its own `tokio-postgres` client (kept out of
/// other builds).
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot run in transaction pooling mode in this build",
    note = "for `AsyncPgConnection`, enable ormize's `diesel-postgres-pooling` feature"
)]
pub trait TransactionPoolingConn: DieselConn
where
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, Self, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<Self::Backend>,
{
    /// Open a connection for transaction pooling. Postgres opens it inside a
    /// transaction, since `diesel-async` prepares its set-up statements;
    /// elsewhere, as `establish`.
    fn establish_for_transaction_pooling(
        url: &str,
    ) -> BoxFut<'_, ::diesel::ConnectionResult<Self>> {
        Box::pin(Self::establish(url))
    }
}

fn diesel_err(e: DieselError) -> OrmError {
    let db = match &e {
        DieselError::DatabaseError(_, info) => Some(info.message().to_string()),
        _ => None,
    };
    super::db_error(&e.to_string(), db)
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

async fn run_execute<C>(c: &mut C, stmt: Stmt) -> Result<ExecResult, OrmError>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    let insert = is_insert(&stmt.sql);
    let n = c.run_execute(stmt).await.map_err(diesel_err)?;
    let last_insert_id = if insert && n > 0 && C::BACKEND != Backend::Postgres {
        c.last_insert_id().await.map_err(diesel_err)?
    } else {
        0
    };
    Ok(ExecResult {
        rows_affected: n as u64,
        last_insert_id,
    })
}

/// A `diesel-async` [`ManagerConfig`] that runs [`DieselConn::on_connect`] on
/// every newly established connection.
pub fn manager_config<C>() -> ManagerConfig<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    setup_config::<C>(establish::<C>, false)
}

fn establish<C>(url: &str) -> BoxFut<'_, ::diesel::ConnectionResult<C>>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    Box::pin(C::establish(url))
}

/// [`manager_config`] for a pooler in transaction mode without prepared
/// statement support: each connection's prepared statement cache is also
/// off (`CacheSize::Disabled`), so no statement outlives its transaction.
/// Wrap the pool in [`super::transaction_pooling`] too, or use
/// [`connect_for_transaction_pooling`]; see [`super::pooling`].
pub fn manager_config_for_transaction_pooling<C>() -> ManagerConfig<C>
where
    C: TransactionPoolingConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    setup_config::<C>(C::establish_for_transaction_pooling, true)
}

/// A new connection's set-up: `establish` it, then [`DieselConn::on_connect`];
/// for transaction pooling (`no_statement_cache`) without a statement cache,
/// and checked on recycling with the simple query protocol.
fn setup_config<C>(
    establish: for<'u> fn(&'u str) -> BoxFut<'u, ::diesel::ConnectionResult<C>>,
    no_statement_cache: bool,
) -> ManagerConfig<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    let mut config = ManagerConfig::<C>::default();
    if no_statement_cache {
        // The default check (`SELECT 1` as a prepared statement) would not
        // survive the pooler; the simple query protocol does.
        config.recycling_method =
            ::diesel_async::pooled_connection::RecyclingMethod::CustomFunction(Box::new(|c| {
                Box::pin(async move {
                    ::diesel_async::SimpleAsyncConnection::batch_execute(c, "SELECT 1").await
                })
            }));
    }
    config.custom_setup = Box::new(move |url| {
        let url = url.to_string();
        Box::pin(async move {
            let mut conn = establish(&url).await?;
            if no_statement_cache {
                conn.set_prepared_statement_cache_size(::diesel::connection::CacheSize::Disabled);
            }
            conn.on_connect()
                .await
                .map_err(|e| ::diesel::ConnectionError::BadConnection(e.to_string()))?;
            Ok(conn)
        })
    });
    config
}

/// A `diesel-async` deadpool pool as an ormize [`Connection`].
pub struct DieselPool<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    pool: AsyncPool<C>,
}

impl<C> Clone for DieselPool<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    fn clone(&self) -> Self {
        DieselPool {
            pool: self.pool.clone(),
        }
    }
}

impl<C> DieselPool<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    /// Wrap a pool you built. Give it [`manager_config`] (or run
    /// [`DieselConn::on_connect`] yourself for SQLite foreign keys), or use
    /// [`connect`].
    pub fn new(pool: AsyncPool<C>) -> Self {
        DieselPool { pool }
    }

    pub fn pool(&self) -> &AsyncPool<C> {
        &self.pool
    }
}

/// An ormize [`super::Pool`] over an existing `diesel-async` deadpool pool.
pub fn pool<C>(pool: AsyncPool<C>) -> super::Pool
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    Arc::new(DieselPool::new(pool))
}

/// An ormize [`super::Pool`] over a new `diesel-async` deadpool pool for `url`.
pub async fn connect<C>(url: &str) -> Result<super::Pool, OrmError>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    Ok(Arc::new(DieselPool::new(
        open_pool(url, manager_config::<C>()).await?,
    )))
}

/// [`connect`] for a pooler in transaction mode without prepared statement
/// support (PgBouncer before 1.21, or `max_prepared_statements = 0`): no
/// statement cache ([`manager_config_for_transaction_pooling`]), and the
/// pool wrapped in [`super::transaction_pooling`]. See [`super::pooling`].
pub async fn connect_for_transaction_pooling<C>(url: &str) -> Result<super::Pool, OrmError>
where
    C: TransactionPoolingConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    let pool = open_pool(url, manager_config_for_transaction_pooling::<C>()).await?;
    Ok(super::transaction_pooling(Arc::new(DieselPool::new(pool))))
}

async fn open_pool<C>(url: &str, config: ManagerConfig<C>) -> Result<AsyncPool<C>, OrmError>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    let manager = AsyncDieselConnectionManager::<C>::new_with_config(url, config);
    let pool = AsyncPool::builder(manager)
        .build()
        .map_err(|e| OrmError::msg(format!("cannot open a database pool: {e}")))?;
    let _ = checkout(&pool).await?;
    Ok(pool)
}

async fn checkout<C>(pool: &AsyncPool<C>) -> Result<Pooled<C>, OrmError>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    pool.get()
        .await
        .map_err(|e| OrmError::msg(format!("cannot get a database connection: {e}")))
}

impl<C> Connection for DieselPool<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    fn backend(&self) -> Backend {
        C::BACKEND
    }

    fn query<'a>(
        &'a self,
        stmt: Stmt,
        columns: &'a [ColumnSpec],
    ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>> {
        Box::pin(async move {
            let mut conn = checkout(&self.pool).await?;
            let rows = conn.run_query(stmt).await.map_err(diesel_err)?;
            Ok(shape(rows, columns))
        })
    }

    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
        Box::pin(async move {
            let mut conn = checkout(&self.pool).await?;
            run_execute(&mut *conn, stmt).await
        })
    }

    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
        Box::pin(async move {
            let mut conn = checkout(&self.pool).await?;
            C::TransactionManager::begin_transaction(&mut *conn)
                .await
                .map_err(diesel_err)?;
            Ok(Box::new(DieselTxn::<C> {
                shared: Some(Arc::new(TxnShared {
                    conn: Mutex::new(conn),
                    pending_rollbacks: AtomicUsize::new(0),
                })),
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

struct TxnShared<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    conn: Mutex<Pooled<C>>,
    /// Uncommitted nested transactions dropped without `commit` / `rollback`.
    pending_rollbacks: AtomicUsize,
}

/// An open `diesel-async` transaction (or savepoint) on one pooled connection.
pub struct DieselTxn<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    shared: Option<Arc<TxnShared<C>>>,
    done: AtomicBool,
}

impl<C> DieselTxn<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    fn shared(&self) -> Result<&Arc<TxnShared<C>>, OrmError> {
        if self.done.load(Ordering::SeqCst) {
            return Err(OrmError::msg("the transaction has already finished"));
        }
        self.shared
            .as_ref()
            .ok_or_else(|| OrmError::msg("the transaction has already finished"))
    }

    async fn flush_rollbacks(shared: &TxnShared<C>, conn: &mut C) -> Result<(), OrmError> {
        loop {
            let pending = shared.pending_rollbacks.swap(0, Ordering::SeqCst);
            if pending == 0 {
                return Ok(());
            }
            for i in 0..pending {
                if let Err(e) = C::TransactionManager::rollback_transaction(conn).await {
                    shared
                        .pending_rollbacks
                        .fetch_add(pending - i, Ordering::SeqCst);
                    return Err(diesel_err(e));
                }
            }
        }
    }
}

impl<C> Connection for DieselTxn<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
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
            let shared = self.shared()?;
            let mut conn = shared.conn.lock().await;
            if self.done.load(Ordering::SeqCst) {
                return Err(OrmError::msg("the transaction has already finished"));
            }
            Self::flush_rollbacks(shared, &mut *conn).await?;
            let rows = conn.run_query(stmt).await.map_err(diesel_err)?;
            Ok(shape(rows, columns))
        })
    }

    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
        Box::pin(async move {
            let shared = self.shared()?;
            let mut conn = shared.conn.lock().await;
            if self.done.load(Ordering::SeqCst) {
                return Err(OrmError::msg("the transaction has already finished"));
            }
            Self::flush_rollbacks(shared, &mut *conn).await?;
            run_execute(&mut *conn, stmt).await
        })
    }

    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
        Box::pin(async move {
            let shared = self.shared()?;
            let mut conn = shared.conn.lock().await;
            if self.done.load(Ordering::SeqCst) {
                return Err(OrmError::msg("the transaction has already finished"));
            }
            Self::flush_rollbacks(shared, &mut *conn).await?;
            C::TransactionManager::begin_transaction(&mut *conn)
                .await
                .map_err(diesel_err)?;
            Ok(Box::new(DieselTxn::<C> {
                shared: Some(shared.clone()),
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

impl<C> Transaction for DieselTxn<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    fn commit(&self) -> BoxFut<'_, Result<(), OrmError>> {
        Box::pin(async move {
            let shared = self.shared()?;
            let mut conn = shared.conn.lock().await;
            if self.done.load(Ordering::SeqCst) {
                return Err(OrmError::msg("the transaction has already finished"));
            }
            Self::flush_rollbacks(shared, &mut *conn).await?;
            if self.done.swap(true, Ordering::SeqCst) {
                return Err(OrmError::msg("the transaction has already finished"));
            }
            C::TransactionManager::commit_transaction(&mut *conn)
                .await
                .map_err(diesel_err)
        })
    }

    fn rollback(&self) -> BoxFut<'_, Result<(), OrmError>> {
        Box::pin(async move {
            if self.done.load(Ordering::SeqCst) {
                return Ok(());
            }
            let Some(shared) = self.shared.as_ref() else {
                return Ok(());
            };
            let mut conn = shared.conn.lock().await;
            if self.done.load(Ordering::SeqCst) {
                return Ok(());
            }
            Self::flush_rollbacks(shared, &mut *conn).await?;
            if self.done.swap(true, Ordering::SeqCst) {
                return Ok(());
            }
            C::TransactionManager::rollback_transaction(&mut *conn)
                .await
                .map_err(diesel_err)
        })
    }

    fn connection(&self) -> &dyn Connection {
        self
    }
}

impl<C> Drop for DieselTxn<C>
where
    C: DieselConn,
    for<'a> ::diesel::dsl::select<::diesel::dsl::AsExprOf<i32, ::diesel::sql_types::Integer>>:
        ::diesel_async::methods::LoadQuery<'a, C, i32>,
    ::diesel::query_builder::SqlQuery: ::diesel::query_builder::QueryFragment<C::Backend>,
{
    fn drop(&mut self) {
        let Some(shared) = self.shared.take() else {
            return;
        };
        if !self.done.swap(true, Ordering::SeqCst) {
            shared.pending_rollbacks.fetch_add(1, Ordering::SeqCst);
        }
        // While an enclosing transaction still holds the connection, its next
        // operation will flush `pending_rollbacks` before running anything.
        let Ok(shared) = Arc::try_unwrap(shared) else {
            return;
        };
        let pending = shared.pending_rollbacks.swap(0, Ordering::SeqCst);
        let mut conn = shared.conn.into_inner();
        if pending == 0 {
            if conn.is_broken() {
                let _ = Pooled::take(conn);
            }
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut ok = true;
                for _ in 0..pending {
                    if let Err(e) = C::TransactionManager::rollback_transaction(&mut *conn).await {
                        tracing::warn!("rolling back a dropped transaction failed: {e}");
                        ok = false;
                        break;
                    }
                }
                if !ok || conn.is_broken() {
                    let _ = Pooled::take(conn);
                }
            });
        } else {
            // No Tokio runtime: detach so the connection closes immediately
            // (rolling back on disconnect) instead of returning open to the pool.
            let _ = Pooled::take(conn);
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
    use ::diesel::sqlite::{Sqlite, SqliteType, SqliteValue};
    use ::diesel::{sql_query, QueryResult};
    use ::diesel_async::{RunQueryDsl, SimpleAsyncConnection};
    use sea_query::Value as V;

    use super::{AsyncSqliteConnection, Backend, BoxFut, DieselConn, DynRow, Stmt};

    type Q = BoxedSqlQuery<'static, Sqlite, SqlQuery>;

    fn bind(q: Q, v: V) -> Q {
        bind_value!(q, v, {
            V::TinyUnsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(i64::from)),
            V::SmallUnsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(i64::from)),
            V::Unsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(i64::from)),
            V::BigUnsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(|x| x as i64)),
            // dates as the text Diesel wrote for their chrono values
            v @ (V::TimeDate(_)
            | V::TimeTime(_)
            | V::TimeDateTime(_)
            | V::TimeDateTimeWithTimeZone(_)) => q.bind::<Nullable<Text>, _>(
                crate::dates::sqlite_text(&v, crate::dates::SqliteStamp::Spaced).flatten(),
            ),
            V::Json(x) => q.bind::<Nullable<Text>, _>(x.map(|j| j.to_string())),
            V::Uuid(x) => q.bind::<Nullable<Text>, _>(x.map(|u| u.to_string())),
            V::Decimal(x) => q.bind::<Nullable<Text>, _>(x.map(|d| d.to_string())),
        })
    }

    fn boxed(stmt: Stmt) -> Q {
        stmt.values
            .into_iter()
            .map(crate::dates::canonical)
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

    impl super::TransactionPoolingConn for AsyncSqliteConnection {}

    impl DieselConn for AsyncSqliteConnection {
        const BACKEND: Backend = Backend::Sqlite;

        fn run_query(&mut self, stmt: Stmt) -> BoxFut<'_, QueryResult<Vec<DynRow>>> {
            Box::pin(async move { boxed(stmt).load(self).await })
        }

        fn run_execute(&mut self, stmt: Stmt) -> BoxFut<'_, QueryResult<usize>> {
            Box::pin(async move { boxed(stmt).execute(self).await })
        }

        fn last_insert_id(&mut self) -> BoxFut<'_, QueryResult<u64>> {
            Box::pin(async move {
                let rows: Vec<DynRow> = sql_query("SELECT last_insert_rowid() AS id")
                    .load(self)
                    .await?;
                Ok(first_u64(rows))
            })
        }

        fn on_connect(&mut self) -> BoxFut<'_, QueryResult<()>> {
            Box::pin(async move {
                self.batch_execute("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
                    .await
            })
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
    use ::diesel::pg::{Pg, PgValue};
    use ::diesel::query_builder::{BoxedSqlQuery, SqlQuery};
    use ::diesel::row::{Field, NamedRow, Row};
    use ::diesel::sql_types as st;
    use ::diesel::{sql_query, QueryResult};
    use ::diesel_async::RunQueryDsl;
    use sea_query::Value as V;

    use super::{
        big_to_value, decimal_to_big, AsyncPgConnection, Backend, BoxFut, DieselConn, DynRow, Stmt,
    };

    type Q = BoxedSqlQuery<'static, Pg, SqlQuery>;

    fn bind(q: Q, v: V) -> Q {
        bind_value!(q, v, {
            V::TinyUnsigned(x) => q.bind::<Nullable<SmallInt>, _>(x.map(i16::from)),
            V::SmallUnsigned(x) => q.bind::<Nullable<Integer>, _>(x.map(i32::from)),
            V::Unsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(i64::from)),
            V::BigUnsigned(x) => q.bind::<Nullable<BigInt>, _>(x.map(|x| x as i64)),
            V::TimeDate(x) => q.bind::<Nullable<Date>, _>(x),
            V::TimeTime(x) => q.bind::<Nullable<Time>, _>(x),
            V::TimeDateTime(x) => q.bind::<Nullable<Timestamp>, _>(x),
            V::TimeDateTimeWithTimeZone(x) => q.bind::<Nullable<Timestamptz>, _>(x),
            V::Json(x) => q.bind::<Nullable<Jsonb>, _>(x.map(|j| *j)),
            V::Uuid(x) => q.bind::<Nullable<Uuid>, _>(x),
            V::Decimal(x) => q.bind::<Nullable<Numeric>, _>(x.map(decimal_to_big)),
        })
    }

    fn boxed(stmt: Stmt) -> Q {
        stmt.values
            .into_iter()
            .map(crate::dates::canonical)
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
            1082 => V::TimeDate(Some(<time::Date as FromSql<st::Date, Pg>>::from_sql(raw)?)),
            1083 => V::TimeTime(Some(<time::Time as FromSql<st::Time, Pg>>::from_sql(raw)?)),
            1114 => V::TimeDateTime(Some(<time::PrimitiveDateTime as FromSql<
                st::Timestamp,
                Pg,
            >>::from_sql(raw)?)),
            1184 => V::TimeDateTimeWithTimeZone(Some(<time::OffsetDateTime as FromSql<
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

    #[cfg(feature = "diesel-postgres-pooling")]
    impl super::TransactionPoolingConn for AsyncPgConnection {
        /// `diesel-async` sets a new connection up (`SET TIME ZONE`, `SET
        /// CLIENT_ENCODING`) with named prepared statements, each parsed and
        /// executed in separate round trips: behind a pooler in transaction
        /// mode without prepared statement support they may reach different
        /// server connections. So the client is opened here, a transaction
        /// begun on it (simple query protocol), the connection set up inside
        /// it, and the transaction committed. (The pooler keeps those two
        /// settings across server connections: PgBouncer tracks `TimeZone`
        /// and `client_encoding`.) No TLS, as `establish`.
        fn establish_for_transaction_pooling(
            url: &str,
        ) -> BoxFut<'_, ::diesel::ConnectionResult<Self>> {
            use ::diesel::ConnectionError;
            Box::pin(async move {
                let bad = |e: tokio_postgres::Error| ConnectionError::BadConnection(e.to_string());
                let (client, mut connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
                    .await
                    .map_err(bad)?;
                // The connection must be driven while `BEGIN` runs; it is
                // handed to diesel-async afterwards.
                {
                    use std::future::Future;
                    use std::task::Poll;
                    let mut begin = std::pin::pin!(client.batch_execute("BEGIN"));
                    std::future::poll_fn(|cx| {
                        if let Poll::Ready(r) = begin.as_mut().poll(cx) {
                            return Poll::Ready(r.map_err(bad));
                        }
                        match std::pin::Pin::new(&mut connection).poll(cx) {
                            Poll::Ready(Err(e)) => Poll::Ready(Err(bad(e))),
                            Poll::Ready(Ok(())) => Poll::Ready(Err(
                                ConnectionError::BadConnection("the connection closed".into()),
                            )),
                            Poll::Pending => Poll::Pending,
                        }
                    })
                    .await?;
                }
                let mut conn =
                    AsyncPgConnection::try_from_client_and_connection(client, connection).await?;
                ::diesel_async::SimpleAsyncConnection::batch_execute(&mut conn, "COMMIT")
                    .await
                    .map_err(ConnectionError::CouldntSetupConfiguration)?;
                Ok(conn)
            })
        }
    }

    impl DieselConn for AsyncPgConnection {
        const BACKEND: Backend = Backend::Postgres;

        fn run_query(&mut self, stmt: Stmt) -> BoxFut<'_, QueryResult<Vec<DynRow>>> {
            Box::pin(async move { boxed(stmt).load(self).await })
        }

        fn run_execute(&mut self, stmt: Stmt) -> BoxFut<'_, QueryResult<usize>> {
            Box::pin(async move { boxed(stmt).execute(self).await })
        }

        fn last_insert_id(&mut self) -> BoxFut<'_, QueryResult<u64>> {
            Box::pin(async { Ok(0) })
        }
    }
}

#[cfg(feature = "mysql")]
mod mysql {
    use ::diesel::deserialize::{self, FromSql, QueryableByName};
    use ::diesel::mysql::{Mysql, MysqlType, MysqlValue};
    use ::diesel::query_builder::{BoxedSqlQuery, SqlQuery};
    use ::diesel::row::{Field, NamedRow, Row};
    use ::diesel::sql_types as st;
    use ::diesel::{sql_query, QueryResult};
    use ::diesel_async::RunQueryDsl;
    use sea_query::Value as V;

    use super::{
        big_to_value, decimal_to_big, AsyncMysqlConnection, Backend, BoxFut, DieselConn, DynRow,
        Stmt,
    };

    type Q = BoxedSqlQuery<'static, Mysql, SqlQuery>;

    fn bind(q: Q, v: V) -> Q {
        bind_value!(q, v, {
            V::TinyUnsigned(x) => q.bind::<Nullable<Unsigned<TinyInt>>, _>(x),
            V::SmallUnsigned(x) => q.bind::<Nullable<Unsigned<SmallInt>>, _>(x),
            V::Unsigned(x) => q.bind::<Nullable<Unsigned<Integer>>, _>(x),
            V::BigUnsigned(x) => q.bind::<Nullable<Unsigned<BigInt>>, _>(x),
            V::TimeDate(x) => q.bind::<Nullable<Date>, _>(x),
            V::TimeTime(x) => q.bind::<Nullable<Time>, _>(x),
            V::TimeDateTime(x) => q.bind::<Nullable<Datetime>, _>(x),
            V::TimeDateTimeWithTimeZone(x) => q.bind::<Nullable<Datetime>, _>(x.map(|d| {
                let d = d.to_offset(time::UtcOffset::UTC);
                time::PrimitiveDateTime::new(d.date(), d.time())
            })),
            V::Json(x) => q.bind::<Nullable<Text>, _>(x.map(|j| j.to_string())),
            // a UUID column is `binary(16)` on MySQL (sea-query's DDL), and
            // sqlx binds a UUID's 16 bytes: so does this
            V::Uuid(x) => q.bind::<Nullable<Binary>, _>(x.map(|u| u.as_bytes().to_vec())),
            V::Decimal(x) => q.bind::<Nullable<Numeric>, _>(x.map(decimal_to_big)),
        })
    }

    fn boxed(stmt: Stmt) -> Q {
        stmt.values
            .into_iter()
            .map(crate::dates::canonical)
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
            MysqlType::Date => V::TimeDate(Some(
                <time::Date as FromSql<st::Date, Mysql>>::from_sql(raw)?,
            )),
            MysqlType::Time => V::TimeTime(Some(
                <time::Time as FromSql<st::Time, Mysql>>::from_sql(raw)?,
            )),
            MysqlType::DateTime => V::TimeDateTime(Some(<time::PrimitiveDateTime as FromSql<
                st::Datetime,
                Mysql,
            >>::from_sql(raw)?)),
            MysqlType::Timestamp => V::TimeDateTime(Some(<time::PrimitiveDateTime as FromSql<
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

    impl super::TransactionPoolingConn for AsyncMysqlConnection {}

    impl DieselConn for AsyncMysqlConnection {
        const BACKEND: Backend = Backend::MySql;

        fn run_query(&mut self, stmt: Stmt) -> BoxFut<'_, QueryResult<Vec<DynRow>>> {
            Box::pin(async move { boxed(stmt).load(self).await })
        }

        fn run_execute(&mut self, stmt: Stmt) -> BoxFut<'_, QueryResult<usize>> {
            Box::pin(async move { boxed(stmt).execute(self).await })
        }

        fn last_insert_id(&mut self) -> BoxFut<'_, QueryResult<u64>> {
            Box::pin(async move {
                let rows: Vec<DynRow> = sql_query("SELECT LAST_INSERT_ID() AS id")
                    .load(self)
                    .await?;
                Ok(
                    match rows.into_iter().next().and_then(|r| r.0.into_iter().next()) {
                        Some((_, V::BigUnsigned(Some(n)))) => n,
                        Some((_, V::BigInt(Some(n)))) => n.max(0) as u64,
                        _ => 0,
                    },
                )
            })
        }
    }
}
