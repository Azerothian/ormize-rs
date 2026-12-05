//! A primary with read replicas, as Sequelize's `replication` option: a
//! `SELECT` outside a transaction goes to the next replica (round robin);
//! every other statement, and every transaction with everything in it, goes
//! to the primary.
//!
//! ```ignore
//! let pool = ReadReplicas::new(primary, vec![replica_a, replica_b]);
//! ```
//!
//! Replicas lag their primary unless replication is synchronous up to
//! applying the change (Postgres `synchronous_commit = remote_apply`): a read
//! right after a write may not see it otherwise, as with Sequelize.

use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use sea_query::Value as SqlValue;

use super::{Backend, BoxFut, ColumnSpec, Connection, ExecResult, Pool, Stmt, Transaction};
use crate::OrmError;

/// Reads on replicas, the rest on the primary. Counts the statements each
/// side ran ([`ReadReplicas::reads`], [`ReadReplicas::writes`]).
pub struct ReadReplicas {
    primary: Pool,
    replicas: Vec<Pool>,
    next: AtomicUsize,
    reads: AtomicUsize,
    writes: AtomicUsize,
}

impl ReadReplicas {
    /// A pool over `primary` and `replicas` (with none, everything runs on
    /// the primary). Every connection must speak the primary's backend.
    pub fn new(primary: Pool, replicas: Vec<Pool>) -> Arc<Self> {
        Arc::new(ReadReplicas {
            primary,
            replicas,
            next: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
        })
    }

    /// Statements (and SeaORM entity reads) sent to a replica.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::Relaxed)
    }

    /// Statements, entity writes and transactions sent to the primary.
    pub fn writes(&self) -> usize {
        self.writes.load(Ordering::Relaxed)
    }

    fn replica(&self) -> &dyn Connection {
        if self.replicas.is_empty() {
            self.writes.fetch_add(1, Ordering::Relaxed);
            return &*self.primary;
        }
        self.reads.fetch_add(1, Ordering::Relaxed);
        let i = self.next.fetch_add(1, Ordering::Relaxed) % self.replicas.len();
        &*self.replicas[i]
    }

    fn primary(&self) -> &dyn Connection {
        self.writes.fetch_add(1, Ordering::Relaxed);
        &*self.primary
    }
}

/// Whether a statement only reads: a `SELECT` (or `WITH ... SELECT`) that
/// locks nothing.
pub fn is_read(sql: &str) -> bool {
    let head = sql.trim_start();
    let word = |w: &str| head.len() >= w.len() && head[..w.len()].eq_ignore_ascii_case(w);
    if !(word("SELECT") || word("WITH")) {
        return false;
    }
    let upper = sql.to_ascii_uppercase();
    !(upper.contains(" FOR UPDATE")
        || upper.contains(" FOR SHARE")
        || upper.contains(" FOR NO KEY UPDATE")
        || upper.contains(" FOR KEY SHARE")
        || upper.contains("INSERT ")
        || upper.contains("UPDATE ")
        || upper.contains("DELETE "))
}

impl Connection for ReadReplicas {
    fn backend(&self) -> Backend {
        self.primary.backend()
    }

    fn query<'a>(
        &'a self,
        stmt: Stmt,
        columns: &'a [ColumnSpec],
    ) -> BoxFut<'a, Result<Vec<Vec<SqlValue>>, OrmError>> {
        let to = if is_read(&stmt.sql) {
            self.replica()
        } else {
            self.primary()
        };
        to.query(stmt, columns)
    }

    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>> {
        self.primary().execute(stmt)
    }

    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>> {
        self.primary().begin()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn for_reads(&self) -> &dyn Connection {
        self.replica().for_reads()
    }

    fn for_writes(&self) -> &dyn Connection {
        self.primary().for_writes()
    }
}

#[cfg(test)]
mod tests {
    use super::is_read;

    #[test]
    fn reads() {
        assert!(is_read("SELECT * FROM \"Tasks\""));
        assert!(is_read("  select count(*) from t"));
        assert!(is_read("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(!is_read("INSERT INTO t VALUES (1) RETURNING *"));
        assert!(!is_read("UPDATE t SET a = 1"));
        assert!(!is_read("SELECT * FROM t FOR UPDATE"));
        assert!(!is_read(
            "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"
        ));
        assert!(!is_read("SET LOCAL ROLE reader"));
    }
}
