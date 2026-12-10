//! Side table writes at the edges: the database still decides an update
//! that only changes side fields, a unique side value never lands on another
//! record's row, a scope may name a side the request excludes, a hook's
//! value for an excluded side is not returned, and a `where` operator is
//! checked as the filter it expands to. SQLite always; the unique clash on
//! MySQL too (`ORMIZE_MYSQL_A` / `ORMIZE_MYSQL_B`, empty databases).

use std::sync::Arc;

use ormize::adapter::{Pool, Stmt};
use ormize::hook::{before_write, WriteOp};
use ormize::permission::{Permission, Scope, ScopeOperation};
use ormize::read::{ListQuery, Reader, Row};
use ormize::scope::ScopeCx;
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry, FORBIDDEN_FIELD, SIDE_NOT_INCLUDED};
use serde_json::{json, Value};

mod common;

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([{
        "name": "Doc",
        "define": {
            "title": { "type": "STRING" },
            "locked": { "type": "INTEGER" }
        },
        "options": {
            "tableName": "docs",
            "timestamps": false,
            "sides": {
                "crm": {
                    "table": "crm_docs",
                    "define": {
                        "owner": { "type": "STRING", "unique": true },
                        "note": { "type": "STRING" }
                    }
                }
            }
        }
    }]))
    .expect("definitions");
    let mut r = Registry::new(defs).expect("registry");
    // `search` stands for a filter on a side field, `byTitle` for one on
    // `title`
    let doc = r.models.get_mut("Doc").expect("Doc");
    doc.methods.where_operators.insert(
        "search".into(),
        Arc::new(|v: &Value| Ok(json!({ "crm.note": { "eq": v } }))),
    );
    doc.methods.where_operators.insert(
        "byTitle".into(),
        Arc::new(|v: &Value| Ok(json!({ "title": { "eq": v } }))),
    );
    // a plugin's hook stamping its side on every update of a `hooked` title
    r.write_hooks.push(before_write(|w| {
        if w.op == WriteOp::Update && w.values.get("title") == Some(&json!("hooked")) {
            w.values.insert("crm.note".into(), json!("stamped"));
        }
        Box::pin(async { Ok(()) })
    }));
    r
}

async fn create_tables(r: &Registry, pool: &Pool) {
    common::create_tables(r, pool).await;
    for side in r.models["Doc"].sides.values() {
        pool.execute(pool.backend().build_schema(&side.create_table()))
            .await
            .expect("side table");
    }
}

/// Excludes side `crm`; scopes `Doc` to `crm.owner = ann` when `scoped`;
/// denies `Doc.title` when `deny_title`.
struct Bag {
    scoped: bool,
    deny_title: bool,
}

impl Permission for Bag {
    fn field(&self, model: &str, field: &str) -> bool {
        !(self.deny_title && model == "Doc" && field == "title")
    }
    fn side(&self, _model: &str, side: &str) -> bool {
        side != "crm"
    }
    fn scope(&self, _model: &str, _op: ScopeOperation, _context: &Value) -> Scope {
        if self.scoped {
            Scope::Filter {
                where_: Some(json!({ "crm.owner": { "eq": "ann" } })),
                set: None,
            }
        } else {
            Scope::Unscoped
        }
    }
    fn has_scope(&self) -> bool {
        self.scoped
    }
}

fn writer<'a>(r: &'a Registry, pool: &'a Pool, scope: Option<&'a ScopeCx>) -> Writer<'a> {
    Writer {
        registry: r,
        backend: pool.backend(),
        conn: &**pool,
        keys: &RawKeys,
        scope,
        args: Value::Null,
    }
}

async fn docs(r: &Registry, pool: &Pool) -> Vec<Row> {
    Reader::new(r, pool.backend())
        .list(
            &**pool,
            "Doc",
            &ListQuery {
                order: vec![("id".into(), false)],
                ..Default::default()
            },
        )
        .await
        .expect("docs")
}

async fn seed(r: &Registry, pool: &Pool) {
    create_tables(r, pool).await;
    writer(r, pool, None)
        .mutate(
            "Doc",
            &MutationArgs {
                create: vec![
                    json!({ "title": "a", "locked": 0, "crm.owner": "ann", "crm.note": "n1" }),
                    json!({ "title": "b", "locked": 1, "crm.owner": "bob", "crm.note": "n2" }),
                    json!({ "title": "c", "locked": 0 }),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("create");
}

/// A unique side value taken by another record fails the write; it never
/// updates that record's side row (MySQL's `ON DUPLICATE KEY UPDATE` would).
async fn unique_clash(r: &Registry, pool: &Pool) {
    let before = docs(r, pool).await;
    let w = writer(r, pool, None);
    let e = w
        .mutate(
            "Doc",
            &MutationArgs {
                update: vec![json!({
                    "where": { "title": { "eq": "c" } },
                    "input": { "crm.owner": "ann", "crm.note": "stolen" }
                })],
                ..Default::default()
            },
        )
        .await
        .expect_err("unique side value");
    assert!(!e.message.is_empty());
    let rows = docs(r, pool).await;
    assert_eq!(rows[0]["crm.owner"], json!("ann"));
    assert_eq!(
        rows[0]["crm.note"], before[0]["crm.note"],
        "a's side row untouched"
    );
    assert_eq!(rows[2]["crm.owner"], Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn side_writes_on_sqlite() {
    let db = common::TempDb::new("side-writes");
    let pool = common::sqlite_pool(&db.0).await;
    let r = registry();
    seed(&r, &pool).await;

    // 1. only a side field changes: the owner's row is still written, so a
    // database that refuses it (here a trigger, as row-level security
    // would) leaves the side alone
    pool.execute(Stmt::raw(
        "CREATE TRIGGER refuse_locked BEFORE UPDATE ON docs WHEN OLD.locked = 1 \
         BEGIN SELECT RAISE(IGNORE); END",
    ))
    .await
    .expect("trigger");
    let w = writer(&r, &pool, None);
    let note = |title: &str, note: &str| MutationArgs {
        update: vec![json!({
            "where": { "title": { "eq": title } },
            "input": { "crm.note": note }
        })],
        ..Default::default()
    };
    let updated = w.mutate("Doc", &note("b", "new")).await.expect("refused");
    assert!(updated.is_empty(), "{updated:?}");
    let updated = w.mutate("Doc", &note("a", "new")).await.expect("allowed");
    assert_eq!(updated.len(), 1);
    let rows = docs(&r, &pool).await;
    assert_eq!(rows[0]["crm.note"], json!("new"));
    assert_eq!(
        rows[1]["crm.note"],
        json!("n2"),
        "the refused record's side"
    );

    unique_clash(&r, &pool).await;

    // 3. a scope may name a side the request excludes: it narrows the
    // write, and is not refused as the client's filter would be
    let scoped = ScopeCx::new(
        Some(Arc::new(Bag {
            scoped: true,
            deny_title: false,
        })),
        json!({}),
    );
    let sw = writer(&r, &pool, Some(&scoped));
    let updated = sw
        .mutate(
            "Doc",
            &MutationArgs {
                update: vec![json!({ "where": {}, "input": { "title": "a2" } })],
                ..Default::default()
            },
        )
        .await
        .expect("scope naming an excluded side");
    assert_eq!(updated.len(), 1, "only ann's");
    assert!(
        updated[0].get("crm.owner").is_none(),
        "excluded side absent: {:?}",
        updated[0]
    );
    // the client naming it is still refused
    let e = sw
        .mutate(
            "Doc",
            &MutationArgs {
                update: vec![json!({
                    "where": { "crm.owner": { "eq": "ann" } },
                    "input": { "title": "x" }
                })],
                ..Default::default()
            },
        )
        .await
        .expect_err("client names an excluded side");
    assert_eq!(e.code(), Some(SIDE_NOT_INCLUDED), "{e:?}");

    // 4. a hook's value for an excluded side is written, not returned
    let lax = ScopeCx::new(
        Some(Arc::new(Bag {
            scoped: false,
            deny_title: false,
        })),
        json!({}),
    );
    let updated = writer(&r, &pool, Some(&lax))
        .mutate(
            "Doc",
            &MutationArgs {
                update: vec![json!({
                    "where": { "title": { "eq": "c" } },
                    "input": { "title": "hooked" }
                })],
                ..Default::default()
            },
        )
        .await
        .expect("hooked");
    assert_eq!(updated.len(), 1);
    assert!(updated[0].get("crm.note").is_none(), "{:?}", updated[0]);
    assert_eq!(docs(&r, &pool).await[2]["crm.note"], json!("stamped"));

    // 5. a `where` operator is checked as the filter it expands to
    let mut reader = Reader::new(&r, pool.backend());
    reader.permission = Some(Arc::new(Bag {
        scoped: false,
        deny_title: true,
    }));
    let q = |w: Value| ListQuery {
        where_: Some(w),
        ..Default::default()
    };
    let e = reader
        .list(&*pool, "Doc", &q(json!({ "search": "new" })))
        .await
        .expect_err("operator over an excluded side");
    assert_eq!(e.code(), Some(SIDE_NOT_INCLUDED), "{e:?}");
    let e = reader
        .list(&*pool, "Doc", &q(json!({ "byTitle": "a2" })))
        .await
        .expect_err("operator over a denied field");
    assert_eq!(e.code(), Some(FORBIDDEN_FIELD), "{e:?}");
    // without a permission, both run
    let plain = Reader::new(&r, pool.backend());
    let rows = plain
        .list(&*pool, "Doc", &q(json!({ "search": "new" })))
        .await
        .expect("search");
    assert_eq!(rows.len(), 1);
}

#[cfg(all(feature = "mysql", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn side_unique_clash_on_mysql_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_MYSQL_A") else {
        eprintln!("ORMIZE_MYSQL_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    mysql(&pool).await;
}

#[cfg(all(feature = "mysql", feature = "diesel"))]
#[tokio::test(flavor = "multi_thread")]
async fn side_unique_clash_on_mysql_diesel() {
    let Ok(b) = std::env::var("ORMIZE_MYSQL_B") else {
        eprintln!("ORMIZE_MYSQL_B unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncMysqlConnection>(&b)
            .await
            .expect("connect");
    mysql(&pool).await;
}

#[cfg(feature = "mysql")]
async fn mysql(pool: &Pool) {
    for t in ["crm_docs", "docs"] {
        pool.execute(Stmt::raw(format!("DROP TABLE IF EXISTS `{t}`")))
            .await
            .expect("drop");
    }
    let r = registry();
    seed(&r, pool).await;
    unique_clash(&r, pool).await;
    // an update of a record without a side row yet inserts it; with one,
    // updates it
    let w = writer(&r, pool, None);
    for (title, note) in [("c", "first"), ("c", "second")] {
        w.mutate(
            "Doc",
            &MutationArgs {
                update: vec![json!({
                    "where": { "title": { "eq": title } },
                    "input": { "crm.note": note }
                })],
                ..Default::default()
            },
        )
        .await
        .expect("upsert");
        assert_eq!(docs(&r, pool).await[2]["crm.note"], json!(note));
    }
}
