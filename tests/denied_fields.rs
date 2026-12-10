//! A field the permission denies is refused (`FORBIDDEN_FIELD`, a 403) when
//! a client filter, sort or required relationship names it, never silently
//! dropped; a scope's own filter may name it. SQLite always; Postgres with
//! `ORMIZE_PG_A`.

use std::sync::Arc;

use ormize::adapter::Pool;
use ormize::permission::{Permission, Scope, ScopeOperation};
use ormize::read::{EagerInclude, JoinCount, ListQuery, Reader, Required};
use ormize::scope::ScopeCx;
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, OrmError, Registry, FORBIDDEN_FIELD};
use serde_json::{json, Value};

mod common;

/// Denies `Task.secret`, `Task.ownerId`, `User.email`, `Task.watchers` and
/// (to show the `id` rule) `Task.id`; scopes tasks to `ownerId = 1`.
struct Bag {
    strict: bool,
}

impl Permission for Bag {
    fn field(&self, model: &str, field: &str) -> bool {
        !matches!(
            (model, field),
            ("Task", "secret" | "ownerId" | "id") | ("User", "email") | ("Badge", "code" | "label")
        )
    }
    fn relationship(&self, model: &str, rel: &str, _target: &str) -> bool {
        !(model == "Task" && rel == "watchers")
    }
    fn scope(&self, model: &str, _op: ScopeOperation, _context: &Value) -> Scope {
        match model {
            "Task" => Scope::Filter {
                where_: Some(json!({ "ownerId": { "eq": 1 } })),
                set: None,
            },
            _ => Scope::Unscoped,
        }
    }
    fn has_scope(&self) -> bool {
        true
    }
    fn refuse_denied_fields(&self) -> bool {
        self.strict
    }
}

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        {
            "name": "Badge",
            "define": {
                "code": { "type": "STRING", "primaryKey": true, "writable": true },
                "label": { "type": "STRING" }
            },
            "options": { "timestamps": false }
        },
        {
            "name": "User",
            "define": { "name": { "type": "STRING" }, "email": { "type": "STRING" } },
            "options": { "timestamps": false }
        },
        {
            "name": "Task",
            "define": {
                "title": { "type": "STRING" },
                "secret": { "type": "STRING" },
                "ownerId": { "type": "INTEGER" }
            },
            "options": { "timestamps": false },
            "expose": { "instanceMethods": { "query": {
                "bySecret": { "type": { "$type": "String" }, "orderBy": ["secret"], "where": "secret" }
            } } },
            "relationships": [
                { "type": "belongsTo", "model": "User", "name": "assignee",
                  "options": { "foreignKey": "assigneeId" } },
                { "type": "hasMany", "model": "User", "name": "watchers",
                  "options": { "foreignKey": "watchingId" } }
            ]
        }
    ]))
    .expect("definitions");
    let mut r = Registry::new(defs).expect("registry");
    r.writable_foreign_keys();
    r
}

fn forbidden(e: OrmError, model: &str, field: &str, use_: &str) {
    assert_eq!(e.code(), Some(FORBIDDEN_FIELD), "{e:?}");
    let x = e.extensions.as_ref().unwrap();
    assert_eq!(
        (x["model"].clone(), x["field"].clone(), x["use"].clone()),
        (json!(model), json!(field), json!(use_)),
        "{e:?}"
    );
    assert_eq!(
        e.message,
        format!("Not permitted: `{model}.{field}` cannot be used in a {use_}.")
    );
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
    w.mutate(
        "User",
        &MutationArgs {
            create: vec![
                json!({ "name": "ann", "email": "a@x" }),
                json!({ "name": "bob", "email": "b@x" }),
            ],
            ..Default::default()
        },
    )
    .await
    .expect("users");
    w.mutate(
        "Task",
        &MutationArgs {
            create: vec![
                json!({ "title": "t1", "secret": "s1", "ownerId": 1, "assigneeId": 1 }),
                json!({ "title": "t2", "secret": "s2", "ownerId": 1, "assigneeId": 2 }),
                json!({ "title": "t3", "secret": "s3", "ownerId": 2, "assigneeId": 2 }),
            ],
            ..Default::default()
        },
    )
    .await
    .expect("tasks");

    let plain = Reader::new(&r, pool.backend());
    let mut gated = Reader::new(&r, pool.backend());
    gated.permission = Some(Arc::new(Bag { strict: false }));
    let q = |where_: Value| ListQuery {
        where_: Some(where_),
        ..Default::default()
    };

    // no permission: as before, any field filters
    let rows = plain
        .list(&**pool, "Task", &q(json!({ "secret": { "eq": "s1" } })))
        .await
        .expect("plain");
    assert_eq!(rows.len(), 1);

    // a denied field, wherever the client's filter names it
    for (where_, model, field) in [
        (json!({ "secret": { "eq": "s1" } }), "Task", "secret"),
        (
            json!({ "or": [{ "title": { "eq": "t1" } }, { "ownerId": { "eq": 2 } }] }),
            "Task",
            "ownerId",
        ),
        (
            json!({ "and": [{ "not": { "secret": { "eq": "x" } } }] }),
            "Task",
            "secret",
        ),
        (
            json!({ "assignee": { "is": { "email": { "eq": "a@x" } } } }),
            "User",
            "email",
        ),
        (json!({ "watchers": { "some": {} } }), "Task", "watchers"),
        (json!({ "bySecret": { "eq": "s1" } }), "Task", "secret"),
    ] {
        let e = gated
            .list(&**pool, "Task", &q(where_.clone()))
            .await
            .expect_err("refused");
        forbidden(e, model, field, "filter");
    }
    // sorts: a field, and an exposed method standing for one
    for order in [("secret", false), ("bySecret", true)] {
        let e = gated
            .list(
                &**pool,
                "Task",
                &ListQuery {
                    order: vec![(order.0.into(), order.1)],
                    ..Default::default()
                },
            )
            .await
            .expect_err("sort refused");
        forbidden(e, "Task", "secret", "sort");
    }
    // a required relationship's filter, a count, an eager find, a join count
    let e = gated
        .list(
            &**pool,
            "Task",
            &ListQuery {
                required: vec![Required {
                    relationship: "assignee".into(),
                    where_: Some(json!({ "email": { "eq": "a@x" } })),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await
        .expect_err("required");
    forbidden(e, "User", "email", "filter");
    let e = gated
        .count(&**pool, "Task", &q(json!({ "secret": { "eq": "s1" } })))
        .await
        .expect_err("count");
    forbidden(e, "Task", "secret", "filter");
    let e = gated
        .list_eager(
            &**pool,
            "Task",
            &q(json!({ "secret": { "eq": "s1" } })),
            &["id".into()],
            &[EagerInclude {
                rel: "assignee".into(),
                ..Default::default()
            }],
        )
        .await
        .expect_err("eager");
    forbidden(e, "Task", "secret", "filter");
    let e = gated
        .count_join_rows(
            &**pool,
            "Task",
            &q(json!({ "secret": { "eq": "s1" } })),
            &[JoinCount {
                rel: "assignee".into(),
                ..Default::default()
            }],
        )
        .await
        .expect_err("join count");
    forbidden(e, "Task", "secret", "filter");

    // allowed fields still filter; `id` is always allowed (gqlize's rule),
    // even though this bag denies it
    let rows = gated
        .list(
            &**pool,
            "Task",
            &ListQuery {
                where_: Some(json!({ "id": { "in": [1, 2] }, "assignee": { "is": { "name": { "eq": "ann" } } } })),
                order: vec![("title".into(), true)],
                ..Default::default()
            },
        )
        .await
        .expect("allowed");
    assert_eq!(rows.len(), 1);
    // a scope's filter may name a denied field: it is not the client's
    let rows = gated
        .list(
            &**pool,
            "Task",
            &ListQuery {
                where_: Some(json!({ "title": { "ne": "zzz" } })),
                scope_where: Some(json!({ "ownerId": { "eq": 1 } })),
                ..Default::default()
            },
        )
        .await
        .expect("scope");
    assert_eq!(rows.len(), 2, "the scope filtered");
    let n = gated
        .count(
            &**pool,
            "Task",
            &ListQuery {
                scope_where: Some(json!({ "ownerId": { "eq": 2 } })),
                ..Default::default()
            },
        )
        .await
        .expect("scoped count");
    assert_eq!(n, 1);

    // a required relationship's scope may name a denied field too
    // (`required_scope`); the client's `where_` on it is still checked
    let scoped = |scope: Value| ListQuery {
        required: vec![Required {
            relationship: "assignee".into(),
            where_: Some(json!({ "name": { "ne": "zzz" } })),
            ..Default::default()
        }],
        required_scope: [("assignee".to_string(), scope)].into_iter().collect(),
        order: vec![("title".into(), false)],
        ..Default::default()
    };
    let rows = gated
        .list(
            &**pool,
            "Task",
            &scoped(json!({ "email": { "eq": "a@x" } })),
        )
        .await
        .expect("required scope");
    assert_eq!(
        rows.iter().map(|r| r["title"].clone()).collect::<Vec<_>>(),
        [json!("t1")]
    );
    let n = gated
        .count(
            &**pool,
            "Task",
            &scoped(json!({ "email": { "eq": "b@x" } })),
        )
        .await
        .expect("required scope count");
    assert_eq!(n, 2);
    let e = gated
        .list(
            &**pool,
            "Task",
            &ListQuery {
                required_scope: [("nope".to_string(), json!({}))].into_iter().collect(),
                ..scoped(json!({}))
            },
        )
        .await
        .expect_err("unknown path");
    assert!(
        e.message.contains("names no required relationship"),
        "{e:?}"
    );

    // a primary key of another name than `id` is the row's identity too:
    // filtering and sorting on it are never refused; its other fields are
    w.mutate(
        "Badge",
        &MutationArgs {
            create: vec![json!({ "code": "b1", "label": "one" })],
            ..Default::default()
        },
    )
    .await
    .expect("badge");
    let rows = gated
        .list(
            &**pool,
            "Badge",
            &ListQuery {
                where_: Some(json!({ "code": { "eq": "b1" } })),
                order: vec![("code".into(), true)],
                ..Default::default()
            },
        )
        .await
        .expect("key filter");
    assert_eq!(rows.len(), 1);
    let e = gated
        .list(&**pool, "Badge", &q(json!({ "label": { "eq": "one" } })))
        .await
        .expect_err("label");
    forbidden(e, "Badge", "label", "filter");

    // writes: refused when the permission asks for it; the scope (which
    // names `ownerId`) still applies
    let strict = ScopeCx::new(Some(Arc::new(Bag { strict: true })), json!({}));
    let lax = ScopeCx::new(Some(Arc::new(Bag { strict: false })), json!({}));
    let writer = |scope| Writer {
        registry: &r,
        backend: pool.backend(),
        conn: &**pool,
        keys: &RawKeys,
        scope: Some(scope),
        args: Value::Null,
    };
    let sw = writer(&strict);
    for args in [
        MutationArgs {
            update: vec![
                json!({ "where": { "secret": { "eq": "s1" } }, "input": { "title": "x" } }),
            ],
            ..Default::default()
        },
        MutationArgs {
            delete: vec![json!({ "secret": { "eq": "s1" } })],
            ..Default::default()
        },
        MutationArgs {
            select: vec![json!({ "where": { "secret": { "eq": "s1" } } })],
            ..Default::default()
        },
    ] {
        let e = sw.mutate("Task", &args).await.expect_err("strict write");
        forbidden(e, "Task", "secret", "filter");
    }
    // a nested verb's filter, against its target
    let e = sw
        .mutate(
            "Task",
            &MutationArgs {
                update: vec![json!({
                    "where": { "title": { "eq": "t1" } },
                    "input": { "assignee": { "set": { "email": { "eq": "b@x" } } } }
                })],
                ..Default::default()
            },
        )
        .await
        .expect_err("nested");
    forbidden(e, "User", "email", "filter");
    let updated = sw
        .mutate(
            "Task",
            &MutationArgs {
                update: vec![json!({ "where": { "title": { "ne": "zzz" } }, "input": { "title": "renamed" } })],
                ..Default::default()
            },
        )
        .await
        .expect("allowed write");
    assert_eq!(updated.len(), 2, "the scope (ownerId = 1) still narrows it");
    // a permission that does not ask: as before
    let lw = writer(&lax);
    let updated = lw
        .mutate(
            "Task",
            &MutationArgs {
                update: vec![
                    json!({ "where": { "secret": { "eq": "s2" } }, "input": { "title": "again" } }),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("lax write");
    assert_eq!(updated.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn denied_fields_on_sqlite() {
    let db = common::TempDb::new("denied");
    let pool = common::sqlite_pool(&db.0).await;
    exercise(&pool).await;
}

#[cfg(all(feature = "postgres", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn denied_fields_on_postgres() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    for t in ["Tasks", "Users", "Badges"] {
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
    for t in ["Tasks", "Users", "Badges"] {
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
async fn denied_fields_on_mysql_sea_orm() {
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
async fn denied_fields_on_mysql_diesel() {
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
