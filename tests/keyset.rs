//! Keyset paging (`ListQuery::after`): pages follow on from the previous
//! page's last row in the list's order (the declared sort, then the
//! primary key), with no row skipped or repeated, whatever the duplicates
//! in the sort. SQLite always; Postgres with `ORMIZE_PG_A` (SeaORM) and
//! `ORMIZE_PG_B` (Diesel).

use ormize::adapter::Pool;
use ormize::read::{EagerInclude, ListQuery, Reader, Row};
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry};
use serde_json::{json, Value};

mod common;

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        {
            "name": "Event",
            "define": {
                "title": { "type": "STRING" },
                "rank": { "type": "INTEGER" },
                "at": { "type": "DATE" }
            },
            "options": { "timestamps": false },
            "relationships": [
                { "type": "hasMany", "model": "Note", "name": "notes",
                  "options": { "foreignKey": "eventId" } }
            ]
        },
        {
            "name": "Note",
            "define": { "body": { "type": "STRING" } },
            "options": { "timestamps": false }
        }
    ]))
    .expect("definitions");
    Registry::new(defs).expect("registry")
}

/// Every page of `order` (and `where_`), `size` rows at a time, by cursor.
async fn pages(
    r: &Registry,
    pool: &Pool,
    order: &[(&str, bool)],
    where_: Option<Value>,
    size: u64,
) -> Vec<Vec<i64>> {
    let reader = Reader::new(r, pool.backend());
    let order: Vec<(String, bool)> = order.iter().map(|(f, d)| (f.to_string(), *d)).collect();
    let mut out = Vec::new();
    let mut after = None;
    loop {
        let rows = reader
            .list(
                &**pool,
                "Event",
                &ListQuery {
                    where_: where_.clone(),
                    order: order.clone(),
                    limit: Some(size),
                    after: after.clone(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("page: {e}"));
        if rows.is_empty() {
            return out;
        }
        after = Some(
            reader
                .cursor("Event", &order, rows.last().unwrap())
                .expect("cursor"),
        );
        out.push(rows.iter().map(id).collect());
    }
}

fn id(r: &Row) -> i64 {
    r["id"].as_i64().unwrap()
}

/// The whole list in one read, in `order`.
async fn all(r: &Registry, pool: &Pool, order: &[(&str, bool)], where_: Option<Value>) -> Vec<i64> {
    Reader::new(r, pool.backend())
        .list(
            &**pool,
            "Event",
            &ListQuery {
                where_,
                order: order.iter().map(|(f, d)| (f.to_string(), *d)).collect(),
                ..Default::default()
            },
        )
        .await
        .expect("all")
        .iter()
        .map(id)
        .collect()
}

async fn exercise(pool: &Pool) {
    let r = registry();
    common::create_tables(&r, pool).await;
    let w = Writer {
        registry: &r,
        backend: pool.backend(),
        conn: &**pool,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    };
    // ranks and days with many duplicates
    let create: Vec<Value> = (0..23)
        .map(|i| {
            json!({
                "title": format!("t{}", (i * 7) % 5),
                "rank": (i * 5) % 4,
                "at": format!("2024-03-{:02}T10:00:00.000Z", 1 + (i % 3)),
                "notes": { "create": [{ "body": format!("n{i}") }] }
            })
        })
        .collect();
    w.mutate(
        "Event",
        &MutationArgs {
            create,
            ..Default::default()
        },
    )
    .await
    .expect("create");

    for order in [
        vec![],
        vec![("rank", false)],
        vec![("rank", true)],
        vec![("rank", true), ("title", false)],
        vec![("at", true), ("rank", false)],
        vec![("id", true)],
    ] {
        for size in [1, 4, 7, 50] {
            let got = pages(&r, pool, &order, None, size).await;
            let flat: Vec<i64> = got.iter().flatten().copied().collect();
            assert_eq!(
                flat,
                all(&r, pool, &order, None).await,
                "{order:?} by {size}"
            );
            assert!(got.iter().all(|p| p.len() as u64 <= size));
        }
    }
    // with a filter
    let where_ = Some(json!({ "rank": { "gte": 2 } }));
    let flat: Vec<i64> = pages(&r, pool, &[("title", false)], where_.clone(), 3)
        .await
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(flat, all(&r, pool, &[("title", false)], where_).await);
    assert!(!flat.is_empty());

    // an eager find pages the same way
    let reader = Reader::new(&r, pool.backend());
    let order = vec![("rank".to_string(), false)];
    let first = all(&r, pool, &[("rank", false)], None).await;
    let cursor = reader
        .cursor(
            "Event",
            &order,
            &reader
                .by_pk(&**pool, "Event", &json!(first[9]))
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    let eager = reader
        .list_eager(
            &**pool,
            "Event",
            &ListQuery {
                order: order.clone(),
                limit: Some(3),
                after: Some(cursor),
                ..Default::default()
            },
            // the root's ordered columns are selected (the outer query orders by them)
            &["id".into(), "rank".into()],
            &[EagerInclude {
                rel: "notes".into(),
                ..Default::default()
            }],
        )
        .await
        .expect("eager");
    let keys: Vec<i64> = eager.iter().map(|e| e.root_key.as_i64().unwrap()).collect();
    assert_eq!(keys, first[10..13]);

    // a cursor must name every ordered field, with a value
    let bad = |after: Value| {
        let reader = &reader;
        let order = order.clone();
        async move {
            reader
                .list(
                    &**pool,
                    "Event",
                    &ListQuery {
                        order,
                        after: after.as_object().cloned(),
                        ..Default::default()
                    },
                )
                .await
                .expect_err("bad cursor")
                .message
        }
    };
    assert!(bad(json!({ "rank": 1 }))
        .await
        .contains("no value for `id`"));
    assert!(bad(json!({ "rank": null, "id": 3 }))
        .await
        .contains("is null"));
    assert!(bad(json!({ "rank": 1, "id": 3, "title": "x" }))
        .await
        .contains("`after.title` is not an ordered field"));
}

#[tokio::test(flavor = "multi_thread")]
async fn keyset_pages_on_sqlite() {
    let db = common::TempDb::new("keyset");
    let pool = common::sqlite_pool(&db.0).await;
    exercise(&pool).await;
}

#[cfg(all(feature = "postgres", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn keyset_pages_on_postgres_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    for t in ["Notes", "Events"] {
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
async fn keyset_pages_on_postgres_diesel() {
    let Ok(b) = std::env::var("ORMIZE_PG_B") else {
        eprintln!("ORMIZE_PG_B unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
        .await
        .expect("connect");
    for t in ["Notes", "Events"] {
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
    for t in ["Notes", "Events"] {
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
async fn keyset_pages_on_mysql_sea_orm() {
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
async fn keyset_pages_on_mysql_diesel() {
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
