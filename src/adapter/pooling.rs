//! Running behind a Postgres pooler in **transaction pooling** mode
//! (PgBouncer `pool_mode = transaction`, Supavisor transaction mode).
//!
//! Such a pooler lends a client a server connection for one transaction, and
//! a statement run outside a transaction is a transaction of its own. Each
//! server connection may then serve many clients, and one client's
//! statements may land on many server connections.
//!
//! What ormize itself keeps per transaction is already safe there: RLS
//! settings are `set_config(…, true)` and the role is `SET LOCAL ROLE`
//! ([`crate::rls::runtime`]), the RLS DDL takes `pg_advisory_xact_lock`, and
//! nothing ormize runs uses `SET`, session advisory locks, `LISTEN` /
//! `NOTIFY`, temporary tables or `lastval()`.
//!
//! What is not safe is the drivers' prepared statements:
//!
//! - sqlx (SeaORM) caches **named** statements (`sqlx_s_N`) per client
//!   connection. A named statement prepared on one server connection is
//!   missing on the next (`prepared statement "sqlx_s_1" does not exist`), or
//!   already there from another client (`... already exists`). With its cache
//!   off (`statement_cache_capacity(0)`) sqlx uses the unnamed statement, but
//!   still parses it and binds it in two round trips, each ending in a
//!   `Sync` at which the pooler may hand the server connection to someone
//!   else. Turning the cache off is therefore **not enough on its own**: the
//!   bind can reach a server connection where another client just parsed
//!   its own unnamed statement (`bind message supplies 1 parameters, but
//!   prepared statement "" requires 2`, or, when the parameters happen to
//!   fit, that other statement run with this one's values).
//! - `diesel-async` (tokio-postgres) always prepares a named statement
//!   (`sN`), cached or not, and closes uncached ones afterwards.
//!
//! Two ways to run:
//!
//! 1. **The pooler keeps prepared statements** (PgBouncer 1.21 or later with
//!    `max_prepared_statements > 0`, or a Supavisor release that supports
//!    named prepared statements in transaction mode; check yours). Nothing
//!    to set: use the adapters as for a direct connection.
//! 2. **Otherwise** (older PgBouncer, `max_prepared_statements = 0`, or to be
//!    safe whatever the pooler): turn the driver's statement cache off and
//!    wrap the pool in [`TransactionPooling`] ([`transaction_pooling`]), which
//!    runs every statement issued outside a transaction in a short
//!    transaction of its own, so its parse, bind and execute (and the close
//!    of an uncached statement) all reach one server connection. The
//!    adapters' `connect_for_transaction_pooling` do both
//!    (`adapter::sea_orm::connect_for_transaction_pooling`,
//!    `adapter::diesel::connect_for_transaction_pooling`; for
//!    `AsyncPgConnection` with the feature `diesel-postgres-pooling`). It
//!    costs a
//!    `BEGIN` and a `COMMIT` per such statement; statements already in a
//!    transaction run as they are.
//!
//! Run migrations and the RLS DDL ([`crate::rls::generate_rls_sql`]) over a
//! direct (or session-mode) connection where you can: DDL with many
//! statements, and tools that keep session state, are simplest there.

use std::any::Any;
use std::sync::Arc;

use sea_query::Value as SqlValue;

use super::{Backend, BoxFut, ColumnSpec, Connection, ExecResult, Pool, Stmt, Transaction};
use crate::OrmError;

/// A pool whose statements outside a transaction each run in a transaction
/// of their own, for a pooler in transaction mode without prepared statement
/// support (see the [module docs](self)). Transactions ([`Connection::begin`])
/// pass through unchanged.
pub struct TransactionPooling {
    inner: Pool,
}

/// `pool` wrapped in [`TransactionPooling`].
pub fn transaction_pooling(pool: Pool) -> Pool {
    Arc::new(TransactionPooling { inner: pool })
}

impl TransactionPooling {
    /// The pool this one wraps.
    pub fn inner(&self) -> &dyn Connection {
        &*self.inner
    }
}

impl Connection for TransactionPooling {
    fn backend(&self) -> Backend {
        self.inner.backend()
    }

    fn query<'a>(
        &'a self,
        stmt: Stmt,
        columns: &'a [ColumnSpec],
    ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>> {
        Box::pin(async move {
            let t = self.inner.begin().await?;
            let rows = t.query(stmt, columns).await?;
            t.commit().await?;
            Ok(rows)
        })
    }

    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
        Box::pin(async move {
            let t = self.inner.begin().await?;
            let r = t.execute(stmt).await?;
            t.commit().await?;
            Ok(r)
        })
    }

    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
        self.inner.begin()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    // The SeaORM entity path recognises this wrapper and opens its own
    // transaction (`adapter::sea_orm::SeaRef::of`), so it must see it.
    fn for_reads(&self) -> &dyn Connection {
        self
    }

    fn for_writes(&self) -> &dyn Connection {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Records what runs where: `pool:<sql>` outside a transaction,
    /// `txn:<sql>` inside one, and the transaction's `begin` / `commit` /
    /// `rollback`.
    #[derive(Default)]
    struct Log(Mutex<Vec<String>>);

    impl Log {
        fn push(&self, s: impl Into<String>) {
            self.0.lock().expect("log").push(s.into());
        }
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().expect("log"))
        }
    }

    struct Fake {
        log: Arc<Log>,
        txn: bool,
        fail: bool,
    }

    impl Connection for Fake {
        fn backend(&self) -> Backend {
            Backend::Postgres
        }
        fn query<'a>(
            &'a self,
            stmt: Stmt,
            _: &'a [ColumnSpec],
        ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>> {
            let at = if self.txn { "txn" } else { "pool" };
            self.log.push(format!("{at}:{}", stmt.sql));
            let fail = self.fail;
            Box::pin(async move {
                if fail {
                    Err(OrmError::msg("boom"))
                } else {
                    Ok(vec![vec![SqlValue::Int(Some(1))]])
                }
            })
        }
        fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
            let at = if self.txn { "txn" } else { "pool" };
            self.log.push(format!("{at}:{}", stmt.sql));
            Box::pin(async {
                Ok(ExecResult {
                    rows_affected: 2,
                    last_insert_id: 0,
                })
            })
        }
        fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
            self.log.push("begin");
            let t = Fake {
                log: self.log.clone(),
                txn: true,
                fail: self.fail,
            };
            Box::pin(async move { Ok(Box::new(t) as Box<dyn Transaction>) })
        }
        fn in_transaction(&self) -> bool {
            self.txn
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

    impl Transaction for Fake {
        fn commit(&self) -> BoxFut<'_, Result<(), OrmError>> {
            self.log.push("commit");
            Box::pin(async { Ok(()) })
        }
        fn rollback(&self) -> BoxFut<'_, Result<(), OrmError>> {
            self.log.push("rollback");
            Box::pin(async { Ok(()) })
        }
        fn connection(&self) -> &dyn Connection {
            self
        }
    }

    fn wrapped(fail: bool) -> (Arc<Log>, Pool) {
        let log = Arc::new(Log::default());
        let inner = Arc::new(Fake {
            log: log.clone(),
            txn: false,
            fail,
        });
        (log, transaction_pooling(inner))
    }

    #[tokio::test]
    async fn statements_outside_a_transaction_get_one_of_their_own() {
        let (log, pool) = wrapped(false);
        let cols = [ColumnSpec::new("n", sea_query::ColumnType::Integer)];
        let rows = pool.query(Stmt::raw("SELECT 1"), &cols).await.unwrap();
        assert_eq!(rows, vec![vec![SqlValue::Int(Some(1))]]);
        let r = pool.execute(Stmt::raw("DELETE FROM t")).await.unwrap();
        assert_eq!(r.rows_affected, 2);
        assert_eq!(
            log.take(),
            [
                "begin",
                "txn:SELECT 1",
                "commit",
                "begin",
                "txn:DELETE FROM t",
                "commit"
            ]
        );
        assert!(!pool.in_transaction());
        assert_eq!(pool.backend(), Backend::Postgres);
    }

    #[tokio::test]
    async fn a_transaction_passes_through() {
        let (log, pool) = wrapped(false);
        let t = pool.begin().await.unwrap();
        assert!(t.in_transaction());
        t.execute(Stmt::raw("UPDATE t SET a = 1")).await.unwrap();
        t.execute(Stmt::raw("UPDATE t SET b = 1")).await.unwrap();
        t.commit().await.unwrap();
        assert_eq!(
            log.take(),
            [
                "begin",
                "txn:UPDATE t SET a = 1",
                "txn:UPDATE t SET b = 1",
                "commit"
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_statement_is_not_committed() {
        let (log, pool) = wrapped(true);
        let cols = [ColumnSpec::new("n", sea_query::ColumnType::Integer)];
        assert!(pool.query(Stmt::raw("SELECT 1"), &cols).await.is_err());
        // The fake's drop does nothing; a real transaction rolls back there.
        assert_eq!(log.take(), ["begin", "txn:SELECT 1"]);
    }

    #[test]
    fn the_wrapper_is_what_the_entity_path_sees() {
        let (_, pool) = wrapped(false);
        assert!(pool.for_reads().as_any().is::<TransactionPooling>());
        assert!(pool.for_writes().as_any().is::<TransactionPooling>());
        let w = pool
            .as_any()
            .downcast_ref::<TransactionPooling>()
            .expect("wrapper");
        assert!(w.inner().as_any().is::<Fake>());
    }
}
