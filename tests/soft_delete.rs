//! More soft-delete columns (`options.softDelete`): set with `deletedAt`
//! by every delete (`$context.<path>`, `$uuid`, `$now`, literals), cleared
//! with it by every restore, root or nested. SQLite always; Postgres with
//! `ORMIZE_PG_A` (SeaORM) and `ORMIZE_PG_B` (Diesel).

use ormize::adapter::Pool;
use ormize::read::{Deleted, ListQuery, Reader, Row};
use ormize::scope::ScopeCx;
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry};
use serde_json::{json, Value};

mod common;

fn definitions() -> Value {
    json!([
        {
            "name": "Folder",
            "define": { "name": { "type": "STRING" } },
            "relationships": [
                { "type": "hasMany", "model": "Record", "name": "records",
                  "options": { "foreignKey": "folderId" } }
            ]
        },
        {
            "name": "Record",
            "define": {
                "title": { "type": "STRING" },
                "deletedAt": { "type": "DATE", "field": "deleted_at" },
                "deletedBy": { "type": "INTEGER", "field": "deleted_by" },
                "deletionId": { "type": "UUID", "field": "deletion_id" },
                "deletedOn": { "type": "DATE", "field": "deleted_on" },
                "reason": { "type": "STRING" }
            },
            "options": {
                "paranoid": true,
                "softDelete": {
                    "deletedBy": "$context.user.id",
                    "deletionId": "$uuid",
                    "deletedOn": "$now",
                    "reason": "removed"
                }
            }
        }
    ])
}

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(definitions()).expect("definitions");
    let mut r = Registry::new(defs).expect("registry");
    r.writable_foreign_keys();
    r
}

async fn records(r: &Registry, pool: &Pool) -> Vec<Row> {
    Reader::new(r, pool.backend())
        .list(
            &**pool,
            "Record",
            &ListQuery {
                deleted: Deleted::Include,
                order: vec![("title".into(), false)],
                ..Default::default()
            },
        )
        .await
        .expect("records")
}

fn stamped(row: &Row) -> (Value, Value, Value, Value, Value) {
    (
        row["deletedAt"].clone(),
        row["deletedBy"].clone(),
        row["deletionId"].clone(),
        row["deletedOn"].clone(),
        row["reason"].clone(),
    )
}

async fn exercise(pool: &Pool) {
    let r = registry();
    common::create_tables(&r, pool).await;
    let scope = ScopeCx::new(None, json!({ "user": { "id": 7 } }));
    let w = Writer {
        registry: &r,
        backend: pool.backend(),
        conn: &**pool,
        keys: &RawKeys,
        scope: Some(&scope),
        args: Value::Null,
    };
    w.mutate(
        "Folder",
        &MutationArgs {
            create: vec![json!({
                "name": "f",
                "records": { "create": [{ "title": "a" }, { "title": "b" }, { "title": "c" }] }
            })],
            ..Default::default()
        },
    )
    .await
    .expect("create");

    // one delete of two rows: stamped together, one deletion id
    let deleted = w
        .mutate(
            "Record",
            &MutationArgs {
                delete: vec![json!({ "title": { "in": ["a", "b"] } })],
                ..Default::default()
            },
        )
        .await
        .expect("delete");
    assert_eq!(deleted.len(), 2);
    let rows = records(&r, pool).await;
    let (a, b, c) = (stamped(&rows[0]), stamped(&rows[1]), stamped(&rows[2]));
    assert!(!a.0.is_null() && !a.3.is_null(), "{a:?}");
    assert_eq!(a.1, json!(7), "deleted by the context's user");
    assert_eq!(a.4, json!("removed"));
    assert!(a.2.as_str().is_some_and(|s| s.len() == 36), "{a:?}");
    assert_eq!(a.2, b.2, "one deletion id per delete");
    assert_eq!(
        c,
        (
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        )
    );
    // the returned rows carry what was written
    assert_eq!(deleted[0]["deletionId"], a.2);
    assert_eq!(deleted[0]["deletedBy"], json!(7));

    // another delete: another id
    w.mutate(
        "Record",
        &MutationArgs {
            delete: vec![json!({ "title": { "eq": "c" } })],
            ..Default::default()
        },
    )
    .await
    .expect("delete c");
    let rows = records(&r, pool).await;
    assert_ne!(stamped(&rows[2]).2, a.2);

    // a root restore clears them all together
    let restored = w
        .mutate(
            "Record",
            &MutationArgs {
                restore: vec![json!({ "title": { "eq": "a" } })],
                ..Default::default()
            },
        )
        .await
        .expect("restore");
    assert_eq!(
        stamped(&restored[0]),
        (
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        )
    );
    // so does a nested one
    w.mutate(
        "Folder",
        &MutationArgs {
            update: vec![json!({
                "where": {},
                "input": { "records": { "restore": { "title": { "eq": "b" } } } }
            })],
            ..Default::default()
        },
    )
    .await
    .expect("nested restore");
    let rows = records(&r, pool).await;
    for row in &rows[..2] {
        assert_eq!(
            stamped(row),
            (
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null
            ),
            "{row:?}"
        );
    }
    assert!(!stamped(&rows[2]).0.is_null(), "c stays deleted");
}

#[test]
fn soft_delete_columns_are_validated() {
    let mut defs = definitions();
    defs[1]["options"]["paranoid"] = json!(false);
    let e = Registry::new(serde_json::from_value(defs).unwrap()).expect_err("not paranoid");
    assert!(e.0.contains("is not paranoid"), "{e}");
    let mut defs = definitions();
    defs[1]["options"]["softDelete"]["nope"] = json!("$now");
    let e = Registry::new(serde_json::from_value(defs).unwrap()).expect_err("unknown field");
    assert!(e.0.contains("'nope'"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn soft_delete_columns_on_sqlite() {
    let db = common::TempDb::new("soft-delete");
    let pool = common::sqlite_pool(&db.0).await;
    exercise(&pool).await;
}

#[cfg(all(feature = "postgres", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn soft_delete_columns_on_postgres_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    for t in ["Records", "Folders"] {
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
async fn soft_delete_columns_on_postgres_diesel() {
    let Ok(b) = std::env::var("ORMIZE_PG_B") else {
        eprintln!("ORMIZE_PG_B unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
        .await
        .expect("connect");
    for t in ["Records", "Folders"] {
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
    for t in ["Records", "Folders"] {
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
async fn soft_delete_columns_on_mysql_sea_orm() {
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
async fn soft_delete_columns_on_mysql_diesel() {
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
