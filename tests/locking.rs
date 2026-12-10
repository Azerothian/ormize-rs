//! Optimistic locking (`options.version`): every update, delete and
//! restore checks the row is still at the version it was read at (and at
//! the version the caller names, when it names one) and raises it; a row
//! that moved on is refused as `STALE`. SQLite always; Postgres with
//! `ORMIZE_PG_A` (SeaORM) and `ORMIZE_PG_B` (Diesel).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ormize::adapter::Pool;
use ormize::hook::{before_write, WriteOp};
use ormize::read::{Deleted, ListQuery, Reader, Row};
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, OrmError, Registry, STALE};
use sea_query::{Alias, Expr, ExprTrait, Query};
use serde_json::{json, Value};

mod common;

/// `Doc`: `version: true`, paranoid. `Note`: its own `rev` field, hard
/// deletes. `interfere` makes the next update of a `Doc` find its row
/// moved on (a concurrent writer between the read and the write).
fn registry(interfere: Arc<AtomicBool>) -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        {
            "name": "Doc",
            "define": { "title": { "type": "STRING" } },
            "options": { "version": true, "paranoid": true }
        },
        {
            "name": "Note",
            "define": {
                "body": { "type": "STRING" },
                "rev": { "type": "INTEGER", "allowNull": false }
            },
            "options": { "version": "rev", "timestamps": false }
        },
        { "name": "Plain", "define": { "body": { "type": "STRING" } } }
    ]))
    .expect("definitions");
    let mut r = Registry::new(defs).expect("registry");
    let doc = r.models.get_mut("Doc").expect("doc");
    doc.methods.write_hooks.push(before_write(move |w| {
        let interfere = interfere.clone();
        Box::pin(async move {
            if w.op == WriteOp::Update && interfere.swap(false, Ordering::SeqCst) {
                let id = w.current.and_then(|r| r.get("id")).cloned().unwrap();
                let q = Query::update()
                    .table(w.model.table_name())
                    .value(
                        Alias::new("version"),
                        Expr::col(Alias::new("version")).add(1),
                    )
                    .and_where(Expr::col(Alias::new("id")).eq(id.as_i64().unwrap()))
                    .to_owned();
                w.db.execute(w.db.backend().build(&q)).await?;
            }
            Ok(())
        })
    }));
    r
}

fn writer<'a>(r: &'a Registry, pool: &'a Pool) -> Writer<'a> {
    Writer {
        registry: r,
        backend: pool.backend(),
        conn: &**pool,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    }
}

async fn one(r: &Registry, pool: &Pool, model: &str) -> Row {
    let rows = Reader::new(r, pool.backend())
        .list(
            &**pool,
            model,
            &ListQuery {
                deleted: Deleted::Include,
                ..Default::default()
            },
        )
        .await
        .expect("list");
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.into_iter().next().unwrap()
}

fn assert_stale(e: &OrmError, at: i64, expected: i64) {
    assert_eq!(e.code(), Some(STALE), "{e:?}");
    let x = e.extensions.as_ref().unwrap();
    assert_eq!(x["version"], json!(at), "{e:?}");
    assert_eq!(x["expected"], json!(expected), "{e:?}");
}

async fn exercise(pool: &Pool) {
    let interfere = Arc::new(AtomicBool::new(false));
    let r = registry(interfere.clone());
    common::create_tables(&r, pool).await;
    let w = writer(&r, pool);
    let mutate = |args: MutationArgs| {
        let w = &w;
        async move { w.mutate("Doc", &args).await }
    };

    // a new row is at 0; a client cannot write the version
    let created = mutate(MutationArgs {
        create: vec![json!({ "title": "a", "version": 99 })],
        ..Default::default()
    })
    .await
    .expect("create");
    assert_eq!(created[0]["version"], json!(0));

    // each write raises it; a client version in the input is ignored
    let updated = mutate(MutationArgs {
        update: vec![json!({ "where": {}, "input": { "title": "b", "version": 50 } })],
        ..Default::default()
    })
    .await
    .expect("update");
    assert_eq!(updated[0]["version"], json!(1));
    // naming the version it was made from
    let updated = mutate(MutationArgs {
        update: vec![json!({ "where": {}, "input": { "title": "c" }, "version": 1 })],
        ..Default::default()
    })
    .await
    .expect("update at 1");
    assert_eq!(updated[0]["version"], json!(2));
    // a stale version: refused, nothing written
    let e = mutate(MutationArgs {
        update: vec![json!({ "where": {}, "input": { "title": "d" }, "version": 1 })],
        ..Default::default()
    })
    .await
    .expect_err("stale");
    assert_stale(&e, 2, 1);
    assert!(
        e.message.starts_with("stale: the Doc row "),
        "{}",
        e.message
    );
    let row = one(&r, pool, "Doc").await;
    assert_eq!(
        (row["title"].clone(), row["version"].clone()),
        (json!("c"), json!(2))
    );

    // a row that moved on between the read and the write (no version named)
    interfere.store(true, Ordering::SeqCst);
    let e = mutate(MutationArgs {
        update: vec![json!({ "where": {}, "input": { "title": "e" } })],
        ..Default::default()
    })
    .await
    .expect_err("moved on");
    assert_stale(&e, 3, 2);
    let row = one(&r, pool, "Doc").await;
    assert_eq!(
        (row["title"].clone(), row["version"].clone()),
        (json!("c"), json!(2)),
        "the entry rolled back, the interfering write too"
    );

    // a soft delete and a restore at a version
    let e = mutate(MutationArgs {
        delete: vec![json!({ "where": {}, "version": 1 })],
        ..Default::default()
    })
    .await
    .expect_err("stale delete");
    assert_stale(&e, 2, 1);
    let deleted = mutate(MutationArgs {
        delete: vec![json!({ "where": { "title": { "eq": "c" } }, "version": 2 })],
        ..Default::default()
    })
    .await
    .expect("delete");
    assert_eq!(deleted[0]["version"], json!(3));
    let e = w
        .restore_at(&**pool, "Doc", None, Some(2))
        .await
        .expect_err("stale restore");
    assert_stale(&e, 3, 2);
    let restored = w
        .restore_at(&**pool, "Doc", None, Some(3))
        .await
        .expect("restore");
    assert_eq!(restored[0]["version"], json!(4));
    assert!(Value::is_null(&restored[0]["deletedAt"]));

    // a version on a model without one is a mistake, not ignored
    let e = w
        .mutate(
            "Plain",
            &MutationArgs {
                update: vec![json!({ "where": {}, "input": { "body": "x" }, "version": 1 })],
                ..Default::default()
            },
        )
        .await
        .expect_err("no version");
    assert!(e.message.contains("has no version"), "{}", e.message);
    let e = w
        .mutate(
            "Note",
            &MutationArgs {
                create: vec![json!({ "body": "n" })],
                ..Default::default()
            },
        )
        .await
        .expect("note");
    assert_eq!(e[0]["rev"], json!(0));
    // a named version field, and a hard delete at a version
    let e = w
        .delete_at(&**pool, "Note", None, Some(5))
        .await
        .expect_err("stale hard delete");
    assert_stale(&e, 0, 5);
    let gone = w
        .delete_at(&**pool, "Note", None, Some(0))
        .await
        .expect("hard delete");
    assert_eq!(gone.len(), 1);
    let left = Reader::new(&r, pool.backend())
        .count(&**pool, "Note", &ListQuery::default())
        .await
        .expect("count");
    assert_eq!(left, 0);
}

#[test]
fn version_options() {
    let r = registry(Default::default());
    let doc = r.model("Doc").unwrap();
    assert_eq!(doc.version.as_deref(), Some("version"));
    let f = doc.field("version").expect("added field");
    assert!(f.ddl_not_null && f.auto_populated);
    assert_eq!(r.model("Note").unwrap().version.as_deref(), Some("rev"));
    let defs: Vec<Definition> = serde_json::from_value(json!([
        { "name": "Plain", "define": {}, "options": { "version": false } }
    ]))
    .unwrap();
    let plain = Registry::new(defs).unwrap();
    assert!(plain.model("Plain").unwrap().version.is_none());
    assert!(plain.model("Plain").unwrap().field("version").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn versions_on_sqlite() {
    let db = common::TempDb::new("locking");
    let pool = common::sqlite_pool(&db.0).await;
    exercise(&pool).await;
}

#[cfg(all(feature = "postgres", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn versions_on_postgres_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    for t in ["Docs", "Notes", "Plains"] {
        pool.execute(ormize::adapter::Stmt::raw(format!(
            "DROP TABLE IF EXISTS \"{t}\""
        )))
        .await
        .expect("drop");
    }
    exercise(&pool).await;
}

#[cfg(all(feature = "postgres", feature = "diesel"))]
#[tokio::test(flavor = "multi_thread")]
async fn versions_on_postgres_diesel() {
    let Ok(b) = std::env::var("ORMIZE_PG_B") else {
        eprintln!("ORMIZE_PG_B unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
        .await
        .expect("connect");
    for t in ["Docs", "Notes", "Plains"] {
        pool.execute(ormize::adapter::Stmt::raw(format!(
            "DROP TABLE IF EXISTS \"{t}\""
        )))
        .await
        .expect("drop");
    }
    exercise(&pool).await;
}

/// A MySQL pool's tables dropped, for a rerun.
#[cfg(feature = "mysql")]
async fn drop_mysql(pool: &Pool) {
    pool.execute(ormize::adapter::Stmt::raw("SET FOREIGN_KEY_CHECKS = 0"))
        .await
        .expect("fk off");
    for t in ["Docs", "Notes", "Plains"] {
        pool.execute(ormize::adapter::Stmt::raw(format!(
            "DROP TABLE IF EXISTS `{t}`"
        )))
        .await
        .expect("drop");
    }
    pool.execute(ormize::adapter::Stmt::raw("SET FOREIGN_KEY_CHECKS = 1"))
        .await
        .expect("fk on");
}

#[cfg(all(feature = "mysql", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn versions_on_mysql_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_MYSQL_A") else {
        eprintln!("ORMIZE_MYSQL_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    drop_mysql(&pool).await;
    exercise(&pool).await;
}

#[cfg(all(feature = "mysql", feature = "diesel"))]
#[tokio::test(flavor = "multi_thread")]
async fn versions_on_mysql_diesel() {
    let Ok(b) = std::env::var("ORMIZE_MYSQL_B") else {
        eprintln!("ORMIZE_MYSQL_B unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncMysqlConnection>(&b)
            .await
            .expect("connect");
    drop_mysql(&pool).await;
    exercise(&pool).await;
}
