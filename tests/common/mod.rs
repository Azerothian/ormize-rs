//! Helpers shared by the integration tests: a SQLite database file through
//! whichever adapter is compiled in (SeaORM when it is, else Diesel), and
//! the registry's tables created on it.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

use ormize::adapter::Pool;
use ormize::Registry;

/// A fresh database file name under the temp dir (removed by [`TempDb`]).
pub fn temp_db(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("ormize-{name}-{}-{nanos}.db", std::process::id()))
}

/// A database file removed when dropped.
pub struct TempDb(pub PathBuf);

impl TempDb {
    pub fn new(name: &str) -> Self {
        TempDb(temp_db(name))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A pool on the SQLite file at `path`.
#[cfg(feature = "sea-orm")]
pub async fn sqlite_pool(path: &Path) -> Pool {
    let conn = sea_orm::Database::connect(format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .expect("connect");
    ormize::adapter::sea_orm::pool(conn)
}

/// A pool on the SQLite file at `path`.
#[cfg(all(not(feature = "sea-orm"), feature = "diesel"))]
pub async fn sqlite_pool(path: &Path) -> Pool {
    ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncSqliteConnection>(
        &path.display().to_string(),
    )
    .await
    .expect("connect")
}

/// Every model's table, and every plain join table, on `pool`.
pub async fn create_tables(registry: &Registry, pool: &Pool) {
    let backend = pool.backend();
    let mut tables = Vec::new();
    for m in registry.models.values() {
        tables.push(m.entity.clone().expect("entity"));
        for a in m.associations.values() {
            if let Some(e) = a.join.as_ref().and_then(|j| j.entity.clone()) {
                tables.push(e);
            }
        }
    }
    for e in tables {
        let stmt = backend.build_schema(&e.0.create_table(backend));
        let sql = stmt.sql.clone();
        pool.execute(stmt)
            .await
            .unwrap_or_else(|e| panic!("create table: {e}: {sql}"));
    }
}
