//! Async write hooks ([`ormize::hook`]) run inside the write's
//! transaction: an audit row per write and a number from a counter table
//! commit with the record, and a hook's error rolls the record and every
//! write the hooks made back. SQLite always; Postgres with `ORMIZE_PG_A`
//! (SeaORM) and `ORMIZE_PG_B` (Diesel).

use std::sync::Arc;

use ormize::adapter::{ColumnSpec, Pool};
use ormize::hook::{after_write, before_write, WriteOp};
use ormize::read::{Deleted, ListQuery, Reader, Row};
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, OrmError, Registry};
use sea_query::{Alias, Expr, ExprTrait, Query};
use serde_json::{json, Value};

mod common;

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        {
            "name": "Invoice",
            "define": {
                "label": { "type": "STRING" },
                "number": { "type": "INTEGER" }
            },
            "options": { "paranoid": true },
            "relationships": [
                { "type": "hasMany", "model": "Line", "name": "lines",
                  "options": { "foreignKey": "invoiceId" } }
            ]
        },
        {
            "name": "Line",
            "define": { "text": { "type": "STRING" } },
            "options": { "timestamps": false }
        },
        {
            "name": "Audit",
            "define": {
                "model": { "type": "STRING" },
                "op": { "type": "STRING" },
                "soft": { "type": "BOOLEAN" },
                "beforeLabel": { "type": "STRING" },
                "afterLabel": { "type": "STRING" }
            },
            "options": { "timestamps": false }
        },
        {
            "name": "Counter",
            "define": {
                "name": { "type": "STRING", "primaryKey": true, "writable": true },
                "value": { "type": "INTEGER" }
            },
            "options": { "timestamps": false }
        }
    ]))
    .expect("definitions");
    let mut r = Registry::new(defs).expect("registry");

    // every model: an audit row per write, on the write's own connection
    r.write_hooks.push(after_write(|w| {
        Box::pin(async move {
            if w.model.name == "Audit" || w.model.name == "Counter" {
                return Ok(());
            }
            let label = |r: Option<&Row>| {
                r.and_then(|r| r.get("label").or_else(|| r.get("text")))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            let op = match w.op {
                WriteOp::Create => "create",
                WriteOp::Update => "update",
                WriteOp::Delete => "delete",
                WriteOp::Restore => "restore",
            };
            let audit = w.registry.model("Audit").expect("audit");
            let q = Query::insert()
                .into_table(audit.table_name())
                .columns(["model", "op", "soft", "beforeLabel", "afterLabel"].map(Alias::new))
                .values_panic([
                    w.model.name.clone().into(),
                    op.into(),
                    w.soft.into(),
                    label(w.before).into(),
                    label(w.after).into(),
                ])
                .to_owned();
            w.db.execute(w.db.backend().build(&q)).await?;
            Ok(())
        })
    }));

    let invoice = r.models.get_mut("Invoice").expect("invoice");
    // a number from the counter table, issued in the record's transaction
    invoice.methods.write_hooks.push(before_write(|w| {
        Box::pin(async move {
            if w.op != WriteOp::Create {
                return Ok(());
            }
            let counter = w.registry.model("Counter").expect("counter");
            let select = Query::select()
                .column(Alias::new("value"))
                .from(counter.table_name())
                .and_where(Expr::col(Alias::new("name")).eq("invoice"))
                .to_owned();
            let rows =
                w.db.query(
                    w.db.backend().build(&select),
                    &[ColumnSpec::new("value", sea_query::ColumnType::BigInteger)],
                )
                .await?;
            let next = match rows.first().and_then(|r| r.first()) {
                Some(sea_query::Value::BigInt(Some(n))) => n + 1,
                _ => return Err(OrmError::msg("no invoice counter")),
            };
            let update = Query::update()
                .table(counter.table_name())
                .value(Alias::new("value"), next)
                .and_where(Expr::col(Alias::new("name")).eq("invoice"))
                .to_owned();
            w.db.execute(w.db.backend().build(&update)).await?;
            w.values.insert("number".into(), json!(next));
            Ok(())
        })
    }));
    // refuses a label, after the audit and counter writes it rides on
    invoice.methods.write_hooks.push(after_write(|w| {
        Box::pin(async move {
            if w.after.and_then(|r| r.get("label")) == Some(&json!("boom")) {
                return Err(OrmError::msg("boom refused"));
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

async fn rows(r: &Registry, pool: &Pool, model: &str) -> Vec<Row> {
    Reader::new(r, pool.backend())
        .list(
            &**pool,
            model,
            &ListQuery {
                deleted: Deleted::Include,
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{model}: {e}"))
}

async fn audits(r: &Registry, pool: &Pool) -> Vec<String> {
    rows(r, pool, "Audit")
        .await
        .iter()
        .map(|a| {
            format!(
                "{} {}{} {} -> {}",
                a["model"].as_str().unwrap_or_default(),
                a["op"].as_str().unwrap_or_default(),
                if a["soft"] == json!(true) || a["soft"] == json!(1) {
                    " (soft)"
                } else {
                    ""
                },
                a["beforeLabel"].as_str().unwrap_or("-"),
                a["afterLabel"].as_str().unwrap_or("-"),
            )
        })
        .collect()
}

async fn exercise(pool: &Pool) {
    let r = registry();
    common::create_tables(&r, pool).await;
    let w = writer(&r, pool);
    w.mutate(
        "Counter",
        &MutationArgs {
            create: vec![json!({ "name": "invoice", "value": 100 })],
            ..Default::default()
        },
    )
    .await
    .expect("counter");

    // a create, with a nested child: numbered, audited
    let created = w
        .mutate(
            "Invoice",
            &MutationArgs {
                create: vec![json!({ "label": "a", "lines": { "create": [{ "text": "l1" }] } })],
                ..Default::default()
            },
        )
        .await
        .expect("create");
    assert_eq!(created[0]["number"], json!(101), "{created:?}");
    // a refused create: no invoice, no number used, no audit row
    let err = w
        .mutate(
            "Invoice",
            &MutationArgs {
                create: vec![json!({ "label": "boom" })],
                ..Default::default()
            },
        )
        .await
        .expect_err("refused");
    assert_eq!(err.message, "boom refused");
    assert_eq!(rows(&r, pool, "Invoice").await.len(), 1);
    assert_eq!(rows(&r, pool, "Counter").await[0]["value"], json!(101));
    let next = w
        .mutate(
            "Invoice",
            &MutationArgs {
                create: vec![json!({ "label": "b" })],
                ..Default::default()
            },
        )
        .await
        .expect("create b");
    assert_eq!(
        next[0]["number"],
        json!(102),
        "the refused create used no number"
    );

    // an update; a refused update leaves the row and the audit as they were
    w.mutate(
        "Invoice",
        &MutationArgs {
            update: vec![
                json!({ "where": { "label": { "eq": "a" } }, "input": { "label": "a2" } }),
            ],
            ..Default::default()
        },
    )
    .await
    .expect("update");
    w.mutate(
        "Invoice",
        &MutationArgs {
            update: vec![
                json!({ "where": { "label": { "eq": "b" } }, "input": { "label": "boom" } }),
            ],
            ..Default::default()
        },
    )
    .await
    .expect_err("refused update");
    // a soft delete, a restore, a key moved by a relationship verb, and a
    // hard delete of a child
    w.mutate(
        "Invoice",
        &MutationArgs {
            delete: vec![json!({ "label": { "eq": "b" } })],
            ..Default::default()
        },
    )
    .await
    .expect("delete");
    w.mutate(
        "Invoice",
        &MutationArgs {
            restore: vec![json!({ "label": { "eq": "b" } })],
            ..Default::default()
        },
    )
    .await
    .expect("restore");
    w.mutate(
        "Invoice",
        &MutationArgs {
            update: vec![json!({
                "where": { "label": { "eq": "b" } },
                "input": { "lines": { "add": { "text": { "eq": "l1" } } } }
            })],
            ..Default::default()
        },
    )
    .await
    .expect("link");
    w.mutate(
        "Line",
        &MutationArgs {
            delete: vec![json!({ "text": { "eq": "l1" } })],
            ..Default::default()
        },
    )
    .await
    .expect("hard delete");

    assert_eq!(
        audits(&r, pool).await,
        [
            "Invoice create - -> a",
            "Line create - -> l1",
            "Invoice create - -> b",
            "Invoice update a -> a2",
            "Invoice delete (soft) b -> b",
            "Invoice restore b -> b",
            "Line update l1 -> l1",
            "Line delete l1 -> -",
        ]
    );
    let invoices = rows(&r, pool, "Invoice").await;
    let labels: Vec<&str> = invoices
        .iter()
        .filter_map(|i| i["label"].as_str())
        .collect();
    assert_eq!(labels, ["a2", "b"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn write_hooks_run_in_the_transaction_on_sqlite() {
    let db = common::TempDb::new("hooks");
    let pool = common::sqlite_pool(&db.0).await;
    exercise(&pool).await;
}

#[cfg(all(feature = "postgres", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn write_hooks_run_in_the_transaction_on_postgres_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    for t in ["Invoices", "Lines", "Audits", "Counters"] {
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
async fn write_hooks_run_in_the_transaction_on_postgres_diesel() {
    let Ok(b) = std::env::var("ORMIZE_PG_B") else {
        eprintln!("ORMIZE_PG_B unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
        .await
        .expect("connect");
    for t in ["Invoices", "Lines", "Audits", "Counters"] {
        pool.execute(ormize::adapter::Stmt::raw(format!(
            "DROP TABLE IF EXISTS \"{t}\""
        )))
        .await
        .expect("drop");
    }
    exercise(&pool).await;
}

#[test]
fn hooks_compose_through_extensions() {
    let mut r = Registry::new(
        serde_json::from_value(json!([{ "name": "Thing", "define": {} }])).expect("defs"),
    )
    .expect("registry");
    let hook: Arc<dyn ormize::hook::WriteHook> = after_write(|_| Box::pin(async { Ok(()) }));
    r.apply_extensions(
        &ormize::ModelExtensions::new()
            .extend("Thing", |m| m.write_hook(hook.clone()))
            .extend("Thing", |m| m.write_hook(hook.clone())),
    )
    .expect("extend");
    assert_eq!(r.model("Thing").unwrap().methods.write_hooks.0.len(), 2);
}

/// A MySQL pool's tables dropped, for a rerun.
#[cfg(feature = "mysql")]
async fn drop_mysql(pool: &Pool) {
    pool.execute(ormize::adapter::Stmt::raw("SET FOREIGN_KEY_CHECKS = 0"))
        .await
        .expect("fk off");
    for t in ["Invoices", "Lines", "Audits", "Counters"] {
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
async fn write_hooks_run_in_the_transaction_on_mysql_sea_orm() {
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
async fn write_hooks_run_in_the_transaction_on_mysql_diesel() {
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
