//! Flattened 1:1 extension side tables (`options.sides`,
//! `ModelExtension::side_table`): an owner (`billing.invoices`) with two
//! sides in two more schemas (`reports.billing__invoice__ext`,
//! `crm.billing__invoice__ext`), read flat through LEFT JOINs and written in
//! the entry's transaction. Reads (filters, quantifiers, sorts, keyset,
//! counts, eager finds), writes (create, update / upsert, version, soft
//! delete and restore, hard delete, hooks), per-request exclusion
//! (`Permission::side`, `ListQuery::sides`, `SIDE_NOT_INCLUDED`), CSV, the
//! read cache, RLS SQL and DDL. SQLite always (no schemas there: unqualified
//! side tables); MySQL (unqualified too) with `ORMIZE_MYSQL_A` / `_B`;
//! Postgres with `ORMIZE_PG_A` (SeaORM) and `ORMIZE_PG_B`
//! (Diesel).

use std::sync::{Arc, Mutex};

use ormize::adapter::{query_u64, Pool, Stmt};
use ormize::csv::header::side_header;
use ormize::csv::{CsvOperation, RowArgs};
use ormize::hook::{after_write, before_write, WriteOp};
use ormize::permission::Permission;
use ormize::read::{Deleted, EagerInclude, JoinCount, ListQuery, Reader, Required, Row};
use ormize::scope::ScopeCx;
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry, SIDE_NOT_INCLUDED, STALE};
use sea_query::{Alias, Expr, ExprTrait, Query};
use serde_json::{json, Map, Value};

mod common;

/// The owner, its customer and a plain model with a side. On Postgres every
/// table is in a schema of its own kind (`billing`, `reports`, `crm`).
fn definitions(pg: bool) -> Value {
    let schema = |s: &str| if pg { json!(s) } else { Value::Null };
    let side_table = |pg_name: &str, lite: &str| if pg { json!(pg_name) } else { json!(lite) };
    json!([
        {
            "name": "Customer",
            "define": { "name": { "type": "STRING" } },
            "options": { "tableName": "customers", "schema": schema("billing") },
            "relationships": [
                { "type": "hasMany", "model": "Invoice", "name": "invoices",
                  "options": { "foreignKey": "customerId" } }
            ]
        },
        {
            "name": "Invoice",
            "define": {
                "number": { "type": "STRING" },
                "amount": { "type": "INTEGER" },
                "deletedAt": { "type": "DATE" },
                "deletionId": { "type": "STRING" }
            },
            "options": {
                "tableName": "invoices",
                "schema": schema("billing"),
                "paranoid": true,
                "softDelete": { "deletionId": "$uuid" },
                "version": true,
                "sides": {
                    "reports": {
                        "schema": schema("reports"),
                        "table": side_table("billing__invoice__ext", "reports__invoice_ext"),
                        "define": {
                            "category": { "type": "STRING" },
                            "score": { "type": "INTEGER" }
                        },
                        "softDelete": true,
                        "version": "version"
                    },
                    "crm": {
                        "schema": schema("crm"),
                        "table": side_table("billing__invoice__ext", "crm__invoice_ext"),
                        "define": {
                            "ownerName": { "type": "STRING", "field": "owner_name" }
                        }
                    }
                }
            },
            "relationships": [
                { "type": "belongsTo", "model": "Customer", "name": "customer",
                  "options": { "foreignKey": "customerId" } }
            ]
        },
        {
            "name": "Memo",
            "define": { "text": { "type": "STRING" } },
            "options": {
                "tableName": "memos",
                "schema": schema("billing"),
                "timestamps": false,
                "sides": {
                    "crm": {
                        "schema": schema("crm"),
                        "table": side_table("memo_ext", "crm__memo_ext"),
                        "define": { "note": { "type": "STRING" } }
                    }
                }
            }
        }
    ])
}

/// What the write hooks saw: model, op, the values' keys before, the row
/// after.
type Seen = Arc<Mutex<Vec<(String, WriteOp, Option<Vec<String>>, Option<Row>)>>>;

fn registry(pg: bool, seen: &Seen) -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(definitions(pg)).expect("definitions");
    let mut r = Registry::new(defs).expect("registry");
    r.writable_foreign_keys();
    r.cache = Some(Arc::new(ormize::cache::ReadCache::new(
        ormize::cache::CacheOptions::new(Arc::new(ormize::cache::MemoryCacheStore::new(1000))),
    )));
    let before = seen.clone();
    r.write_hooks.push(before_write(move |w| {
        let seen = before.clone();
        Box::pin(async move {
            let keys = w.values.keys().cloned().collect();
            seen.lock()
                .unwrap()
                .push((w.model.name.clone(), w.op, Some(keys), None));
            Ok(())
        })
    }));
    let after = seen.clone();
    r.write_hooks.push(after_write(move |w| {
        let seen = after.clone();
        Box::pin(async move {
            seen.lock()
                .unwrap()
                .push((w.model.name.clone(), w.op, None, w.after.cloned()));
            Ok(())
        })
    }));
    r
}

/// Every table: the owners', then the sides' (`SideTable::create_table`).
async fn create_tables(r: &Registry, pool: &Pool, pg: bool) {
    if pg {
        for s in ["billing", "reports", "crm"] {
            for sql in [
                format!("DROP SCHEMA IF EXISTS \"{s}\" CASCADE"),
                format!("CREATE SCHEMA \"{s}\""),
            ] {
                pool.execute(Stmt::raw(sql)).await.expect("schema");
            }
        }
    }
    common::create_tables(r, pool).await;
    let backend = pool.backend();
    for m in r.models.values() {
        for side in m.sides.values() {
            let stmt = backend.build_schema(&side.create_table());
            let sql = stmt.sql.clone();
            pool.execute(stmt)
                .await
                .unwrap_or_else(|e| panic!("create side table: {e}: {sql}"));
        }
    }
}

/// A side table's rows of `key` matching `cond`.
async fn side_rows(
    r: &Registry,
    pool: &Pool,
    model: &str,
    side: &str,
    key: &Value,
    cond: &[&str],
) -> u64 {
    let s = &r.model(model).unwrap().sides[side];
    let mut q = Query::select();
    q.expr_as(Expr::cust("COUNT(*)"), Alias::new("n"))
        .from(s.table_name())
        .and_where(Expr::col(Alias::new(&s.key)).eq(key.as_i64().unwrap()));
    for c in cond {
        let (col, test) = c.split_once(' ').unwrap();
        let e = Expr::col(Alias::new(col));
        q.and_where(match test {
            "null" => e.is_null(),
            "set" => e.is_not_null(),
            v => e.eq(v.parse::<i64>().unwrap()),
        });
    }
    query_u64(&**pool, pool.backend().build(&q))
        .await
        .expect("side rows")
}

/// Leaves out side `crm` of every model.
struct NoCrm;
impl Permission for NoCrm {
    fn side(&self, _model: &str, side: &str) -> bool {
        side != "crm"
    }
}

fn numbers(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|r| r["number"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn names(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|r| r["name"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn by(field: &str, ops: Value) -> Option<Value> {
    Some(json!({ field: ops }))
}

fn order(field: &str, desc: bool) -> Vec<(String, bool)> {
    vec![(field.to_string(), desc)]
}

fn refused(e: ormize::OrmError, side: &str, field: &str) {
    assert_eq!(e.code(), Some(SIDE_NOT_INCLUDED), "{e:?}");
    let x = e.extensions.unwrap();
    assert_eq!(x["model"], json!("Invoice"));
    assert_eq!(x["side"], json!(side));
    assert_eq!(x["field"], json!(field));
}

async fn list(reader: &Reader<'_>, pool: &Pool, model: &str, q: ListQuery) -> Vec<Row> {
    reader.list(&**pool, model, &q).await.expect("list")
}

async fn exercise(pool: &Pool, pg: bool) {
    let seen: Seen = Default::default();
    let r = registry(pg, &seen);
    create_tables(&r, pool, pg).await;
    let w = Writer {
        registry: &r,
        backend: pool.backend(),
        conn: &**pool,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    };
    let reader = Reader::new(&r, pool.backend());

    // ----- create: the owner, then each side given values ---------------
    w.mutate(
        "Customer",
        &MutationArgs {
            create: vec![
                json!({ "name": "acme", "invoices": { "create": [
                    { "number": "A1", "amount": 10, "reports.category": "x", "reports.score": 5, "crm.ownerName": "ann" },
                    { "number": "A2", "amount": 20, "reports.category": "y", "reports.score": 7 },
                    { "number": "A3", "amount": 30, "reports.score": 1 }
                ] } }),
                json!({ "name": "zed" }),
            ],
            ..Default::default()
        },
    )
    .await
    .expect("create");
    // hooks: once per record, flat values before, the flat row after
    {
        let seen = seen.lock().unwrap();
        let creates: Vec<_> = seen
            .iter()
            .filter(|(m, op, _, _)| m == "Invoice" && *op == WriteOp::Create)
            .collect();
        assert_eq!(creates.len(), 6, "a before and an after per record");
        let a1_before = creates[0].2.as_ref().unwrap();
        assert!(
            a1_before.contains(&"reports.category".to_string()),
            "{a1_before:?}"
        );
        assert!(
            a1_before.contains(&"crm.ownerName".to_string()),
            "{a1_before:?}"
        );
        let a1_after = creates[1].3.as_ref().unwrap();
        assert_eq!(a1_after["reports.category"], json!("x"));
        assert_eq!(a1_after["crm.ownerName"], json!("ann"));
    }

    // ----- reads ------------------------------------------------------------
    let all = list(
        &reader,
        pool,
        "Invoice",
        ListQuery {
            order: order("number", false),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(numbers(&all), ["A1", "A2", "A3"]);
    let (a1, a2, a3) = (&all[0], &all[1], &all[2]);
    assert_eq!(a1["reports.category"], json!("x"));
    assert_eq!(a1["reports.score"], json!(5));
    assert_eq!(a1["crm.ownerName"], json!("ann"));
    // no side row: its fields read as null
    assert_eq!(a2["crm.ownerName"], Value::Null);
    assert!(a2.contains_key("crm.ownerName"));
    assert_eq!(a3["reports.category"], Value::Null);
    let (k1, k2, k3) = (a1["id"].clone(), a2["id"].clone(), a3["id"].clone());
    assert_eq!(side_rows(&r, pool, "Invoice", "crm", &k2, &[]).await, 0);

    // filters on side fields, alone and with the owner's
    let q = |w: Value| ListQuery {
        where_: Some(w),
        order: order("number", false),
        ..Default::default()
    };
    assert_eq!(
        numbers(
            &list(
                &reader,
                pool,
                "Invoice",
                q(json!({ "reports.category": { "eq": "x" } }))
            )
            .await
        ),
        ["A1"]
    );
    assert_eq!(
        numbers(
            &list(
                &reader,
                pool,
                "Invoice",
                q(json!({ "crm.ownerName": null }))
            )
            .await
        ),
        ["A2", "A3"]
    );
    assert_eq!(
        numbers(
            &list(
                &reader,
                pool,
                "Invoice",
                q(json!({ "or": [
            { "reports.score": { "gte": 7 } }, { "crm.ownerName": { "eq": "ann" } }
        ] }))
            )
            .await
        ),
        ["A1", "A2"]
    );
    assert_eq!(
        numbers(
            &list(
                &reader,
                pool,
                "Invoice",
                q(json!({ "amount": { "gt": 10 }, "reports.score": { "lt": 5 } }))
            )
            .await
        ),
        ["A3"]
    );
    // relationship quantifiers into a model with sides
    let cq = |w: Value| ListQuery {
        where_: Some(w),
        order: order("name", false),
        ..Default::default()
    };
    assert_eq!(
        names(
            &list(
                &reader,
                pool,
                "Customer",
                cq(json!({ "invoices": { "some": { "reports.score": { "gte": 7 } } } }))
            )
            .await
        ),
        ["acme"]
    );
    assert_eq!(
        names(
            &list(
                &reader,
                pool,
                "Customer",
                cq(json!({ "invoices": { "none": { "crm.ownerName": { "eq": "ann" } } } }))
            )
            .await
        ),
        ["zed"]
    );
    assert_eq!(
        names(
            &list(
                &reader,
                pool,
                "Customer",
                cq(json!({ "invoices": { "every": { "crm.ownerName": null } } }))
            )
            .await
        ),
        ["zed"]
    );
    assert_eq!(numbers(&list(&reader, pool, "Invoice", q(json!({ "customer": { "is": { "name": { "eq": "acme" } } }, "reports.category": { "eq": "y" } }))).await), ["A2"]);
    // a required relationship's filter on a side field
    let required = list(
        &reader,
        pool,
        "Customer",
        ListQuery {
            required: vec![Required {
                relationship: "invoices".into(),
                where_: by("reports.category", json!({ "eq": "y" })),
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(names(&required), ["acme"]);

    // sorts and keyset pages on a side field
    assert_eq!(
        numbers(
            &list(
                &reader,
                pool,
                "Invoice",
                ListQuery {
                    order: order("reports.score", false),
                    ..Default::default()
                }
            )
            .await
        ),
        ["A3", "A1", "A2"]
    );
    assert_eq!(
        numbers(
            &list(
                &reader,
                pool,
                "Invoice",
                ListQuery {
                    order: order("reports.score", true),
                    ..Default::default()
                }
            )
            .await
        ),
        ["A2", "A1", "A3"]
    );
    let page = |after: Option<Map<String, Value>>| ListQuery {
        order: order("reports.score", false),
        limit: Some(1),
        after,
        ..Default::default()
    };
    let p1 = list(&reader, pool, "Invoice", page(None)).await;
    assert_eq!(numbers(&p1), ["A3"]);
    let cursor = reader
        .cursor("Invoice", &order("reports.score", false), &p1[0])
        .expect("cursor");
    assert_eq!(cursor["reports.score"], json!(1));
    let p2 = list(&reader, pool, "Invoice", page(Some(cursor))).await;
    assert_eq!(numbers(&p2), ["A1"]);
    let cursor = reader
        .cursor("Invoice", &order("reports.score", false), &p2[0])
        .expect("cursor");
    assert_eq!(
        numbers(&list(&reader, pool, "Invoice", page(Some(cursor))).await),
        ["A2"]
    );

    // counts: only the sides the condition names are joined
    let count = |w: Option<Value>| ListQuery {
        where_: w,
        ..Default::default()
    };
    assert_eq!(
        reader
            .count(&**pool, "Invoice", &count(None))
            .await
            .unwrap(),
        3
    );
    assert_eq!(
        reader
            .count(
                &**pool,
                "Invoice",
                &count(by("reports.category", json!({ "eq": "x" })))
            )
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        reader
            .count(
                &**pool,
                "Invoice",
                &count(by("crm.ownerName", json!({ "ne": "zzz" })))
            )
            .await
            .unwrap(),
        1
    );
    let joined = reader
        .count_join_rows(
            &**pool,
            "Customer",
            &count(None),
            &[JoinCount {
                rel: "invoices".into(),
                where_: by("reports.score", json!({ "gte": 5 })),
                ..Default::default()
            }],
        )
        .await
        .unwrap();
    assert_eq!(
        joined, 3,
        "acme's two matching invoices, zed's empty LEFT join"
    );
    assert_eq!(
        reader
            .count_join_rows(
                &**pool,
                "Invoice",
                &count(by("reports.score", json!({ "gte": 5 }))),
                &[JoinCount {
                    rel: "customer".into(),
                    ..Default::default()
                }]
            )
            .await
            .unwrap(),
        2
    );

    // eager finds: an include's sides under `<path>.<side>`, the root's
    // joined in its subquery (filter and order)
    let eager = reader
        .list_eager(
            &**pool,
            "Customer",
            &ListQuery {
                order: order("name", false),
                ..Default::default()
            },
            &["id".into(), "name".into()],
            &[EagerInclude {
                rel: "invoices".into(),
                ..Default::default()
            }],
        )
        .await
        .expect("eager");
    let a1_joined = eager
        .iter()
        .filter_map(|e| e.rows[0].1.as_ref())
        .find(|r| r["number"] == json!("A1"))
        .expect("A1 joined");
    assert_eq!(a1_joined["reports.category"], json!("x"));
    assert_eq!(a1_joined["crm.ownerName"], json!("ann"));
    let eager = reader
        .list_eager(
            &**pool,
            "Invoice",
            &ListQuery {
                where_: by("reports.score", json!({ "gte": 5 })),
                order: order("reports.score", true),
                ..Default::default()
            },
            &[
                "id".into(),
                "number".into(),
                "customerId".into(),
                "reports.score".into(),
            ],
            &[EagerInclude {
                rel: "customer".into(),
                where_: by("name", json!({ "eq": "acme" })),
                ..Default::default()
            }],
        )
        .await
        .expect("eager root");
    let keys: Vec<Value> = eager.iter().map(|e| e.root_key.clone()).collect();
    assert_eq!(keys, [k2.clone(), k1.clone()]);
    assert_eq!(eager[0].rows[0].1.as_ref().unwrap()["name"], json!("acme"));

    // ----- update: the owner's row (its version), then an upsert per side -
    seen.lock().unwrap().clear();
    let updated = w
        .mutate("Invoice", &MutationArgs {
            update: vec![json!({ "where": { "number": { "eq": "A3" } }, "input": { "crm.ownerName": "cat" } })],
            ..Default::default()
        })
        .await
        .expect("upsert a new side row");
    assert_eq!(updated[0]["crm.ownerName"], json!("cat"));
    assert_eq!(
        updated[0]["version"],
        json!(1),
        "the owner's version is raised for a side-only change"
    );
    assert_eq!(side_rows(&r, pool, "Invoice", "crm", &k3, &[]).await, 1);
    {
        let seen = seen.lock().unwrap();
        let ups: Vec<_> = seen
            .iter()
            .filter(|(m, op, _, _)| m == "Invoice" && *op == WriteOp::Update)
            .collect();
        assert_eq!(ups.len(), 2, "one before and one after for the record");
        assert!(ups[0]
            .2
            .as_ref()
            .unwrap()
            .contains(&"crm.ownerName".to_string()));
        assert_eq!(ups[1].3.as_ref().unwrap()["crm.ownerName"], json!("cat"));
    }
    let updated = w
        .mutate("Invoice", &MutationArgs {
            update: vec![json!({ "where": { "number": { "eq": "A1" } }, "input": { "reports.category": "xx", "amount": 11 } })],
            ..Default::default()
        })
        .await
        .expect("upsert an existing side row");
    assert_eq!(updated[0]["reports.category"], json!("xx"));
    assert_eq!(updated[0]["amount"], json!(11));
    assert_eq!(updated[0]["version"], json!(1));
    // the side's version column follows the owner's
    assert_eq!(
        side_rows(&r, pool, "Invoice", "reports", &k1, &["version 1"]).await,
        1
    );
    let e = w
        .mutate("Invoice", &MutationArgs {
            update: vec![json!({ "where": { "number": { "eq": "A1" } }, "input": { "reports.score": 9 }, "version": 0 })],
            ..Default::default()
        })
        .await
        .expect_err("stale");
    assert_eq!(e.code(), Some(STALE));
    // the cache saw the writes
    let a1 = &list(
        &reader,
        pool,
        "Invoice",
        q(json!({ "number": { "eq": "A1" } })),
    )
    .await[0];
    assert_eq!(a1["reports.category"], json!("xx"));
    assert_eq!(a1["reports.score"], json!(5));

    // ----- soft delete and restore stamp the sides that share them --------
    let deleted = w
        .mutate(
            "Invoice",
            &MutationArgs {
                delete: vec![json!({ "number": { "eq": "A1" } })],
                ..Default::default()
            },
        )
        .await
        .expect("soft delete");
    assert_eq!(deleted.len(), 1);
    let deletion = deleted[0]["deletionId"]
        .as_str()
        .expect("deletion id")
        .to_string();
    assert_eq!(
        side_rows(
            &r,
            pool,
            "Invoice",
            "reports",
            &k1,
            &["deletedAt set", "deletionId set", "version 2"]
        )
        .await,
        1
    );
    assert_eq!(
        side_rows(&r, pool, "Invoice", "crm", &k1, &[]).await,
        1,
        "crm keeps its row"
    );
    assert_eq!(
        numbers(&list(&reader, pool, "Invoice", q(json!({}))).await),
        ["A2", "A3"]
    );
    let with_deleted = list(
        &reader,
        pool,
        "Invoice",
        ListQuery {
            deleted: Deleted::Only,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(with_deleted[0]["reports.category"], json!("xx"));
    assert_eq!(with_deleted[0]["deletionId"], json!(deletion));
    let restored = w
        .mutate(
            "Invoice",
            &MutationArgs {
                restore: vec![json!({ "number": { "eq": "A1" } })],
                ..Default::default()
            },
        )
        .await
        .expect("restore");
    assert_eq!(restored[0]["deletedAt"], Value::Null);
    assert_eq!(
        side_rows(
            &r,
            pool,
            "Invoice",
            "reports",
            &k1,
            &["deletedAt null", "deletionId null", "version 3"]
        )
        .await,
        1
    );

    // ----- hard delete removes the side rows ------------------------------
    let memo = w
        .mutate(
            "Memo",
            &MutationArgs {
                create: vec![json!({ "text": "m", "crm.note": "n" })],
                ..Default::default()
            },
        )
        .await
        .expect("memo");
    assert_eq!(memo[0]["crm.note"], json!("n"));
    let mk = memo[0]["id"].clone();
    assert_eq!(side_rows(&r, pool, "Memo", "crm", &mk, &[]).await, 1);
    w.mutate(
        "Memo",
        &MutationArgs {
            delete: vec![json!({ "text": { "eq": "m" } })],
            ..Default::default()
        },
    )
    .await
    .expect("hard delete");
    assert_eq!(side_rows(&r, pool, "Memo", "crm", &mk, &[]).await, 0);

    // ----- CSV: `ext.field` headers route like inputs ----------------------
    let invoice = r.model("Invoice").unwrap();
    let h = side_header(invoice, "reports.category").unwrap().unwrap();
    assert_eq!(
        (h.field.as_str(), h.filter, h.op.as_deref()),
        ("reports.category", false, None)
    );
    let h = side_header(invoice, "where.reports.score[gte]")
        .unwrap()
        .unwrap();
    assert_eq!(
        (h.field.as_str(), h.filter, h.op.as_deref()),
        ("reports.score", true, Some("gte"))
    );
    assert!(side_header(invoice, "customer.name").unwrap().is_none());
    assert_eq!(
        side_header(invoice, "reports.nope").unwrap_err().code,
        "CSV_HEADER"
    );
    w.write_csv(
        "Invoice",
        CsvOperation::Update,
        &[(
            1,
            RowArgs {
                input: Some(json!({ "reports.category": "csv", "crm.ownerName": "dee" })),
                where_: Some(json!({ "number": { "eq": "A2" } })),
            },
        )],
        None,
    )
    .await
    .expect("csv update");
    let a2 = &list(
        &reader,
        pool,
        "Invoice",
        q(json!({ "number": { "eq": "A2" } })),
    )
    .await[0];
    assert_eq!(
        (&a2["reports.category"], &a2["crm.ownerName"]),
        (&json!("csv"), &json!("dee"))
    );

    // ----- exclusion: absent fields, refused names ---------------------------
    let mut narrow = Reader::new(&r, pool.backend());
    narrow.permission = Some(Arc::new(NoCrm));
    let rows = list(
        &narrow,
        pool,
        "Invoice",
        ListQuery {
            order: order("number", false),
            ..Default::default()
        },
    )
    .await;
    assert!(
        rows.iter()
            .all(|r| !r.contains_key("crm.ownerName") && r.contains_key("reports.category")),
        "{rows:?}"
    );
    refused(
        narrow
            .list(
                &**pool,
                "Invoice",
                &q(json!({ "crm.ownerName": { "eq": "ann" } })),
            )
            .await
            .unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    refused(
        narrow
            .count(&**pool, "Invoice", &count(by("crm.ownerName", json!(null))))
            .await
            .unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    refused(
        narrow
            .list(
                &**pool,
                "Invoice",
                &ListQuery {
                    order: order("crm.ownerName", false),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    let mut after = Map::new();
    after.insert("crm.ownerName".into(), json!("a"));
    after.insert("id".into(), json!(1));
    refused(
        narrow
            .list(
                &**pool,
                "Invoice",
                &ListQuery {
                    after: Some(after),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    refused(
        narrow
            .list(
                &**pool,
                "Customer",
                &cq(json!({ "invoices": { "some": { "crm.ownerName": null } } })),
            )
            .await
            .unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    refused(
        narrow
            .list_eager(
                &**pool,
                "Customer",
                &ListQuery::default(),
                &["id".into()],
                &[EagerInclude {
                    rel: "invoices".into(),
                    where_: by("crm.ownerName", json!(null)),
                    ..Default::default()
                }],
            )
            .await
            .unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    // an eager include leaves out an excluded side too
    let eager = narrow
        .list_eager(
            &**pool,
            "Customer",
            &ListQuery::default(),
            &["id".into(), "name".into()],
            &[EagerInclude {
                rel: "invoices".into(),
                ..Default::default()
            }],
        )
        .await
        .expect("eager narrow");
    let joined = eager
        .iter()
        .find_map(|e| e.rows[0].1.clone())
        .expect("an invoice");
    assert!(!joined.contains_key("crm.ownerName") && joined.contains_key("reports.score"));
    // ListQuery::sides narrows further
    let only_crm = ListQuery {
        sides: Some(vec!["crm".into()]),
        order: order("number", false),
        ..Default::default()
    };
    let rows = list(&reader, pool, "Invoice", only_crm.clone()).await;
    assert!(rows
        .iter()
        .all(|r| r.contains_key("crm.ownerName") && !r.contains_key("reports.score")));
    refused(
        reader
            .list(
                &**pool,
                "Invoice",
                &ListQuery {
                    where_: by("reports.score", json!({ "gt": 0 })),
                    ..only_crm.clone()
                },
            )
            .await
            .unwrap_err(),
        "reports",
        "reports.score",
    );
    assert!(reader
        .list(
            &**pool,
            "Invoice",
            &ListQuery {
                sides: Some(vec!["nope".into()]),
                ..Default::default()
            }
        )
        .await
        .is_err());
    // with crm narrowed out, still the cached full read is not reused
    assert!(list(&narrow, pool, "Invoice", ListQuery::default())
        .await
        .iter()
        .all(|r| !r.contains_key("crm.ownerName")));

    // writes with an excluded side
    let scope = ScopeCx::new(Some(Arc::new(NoCrm)), json!({}));
    let nw = Writer {
        scope: Some(&scope),
        ..Writer {
            registry: &r,
            backend: pool.backend(),
            conn: &**pool,
            keys: &RawKeys,
            scope: None,
            args: Value::Null,
        }
    };
    refused(
        nw.mutate(
            "Invoice",
            &MutationArgs {
                create: vec![json!({ "number": "A9", "crm.ownerName": "x" })],
                ..Default::default()
            },
        )
        .await
        .unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    refused(
        nw.mutate("Invoice", &MutationArgs { update: vec![json!({ "where": { "number": { "eq": "A2" } }, "input": { "crm.ownerName": "x" } })], ..Default::default() }).await.unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    refused(
        nw.mutate("Invoice", &MutationArgs { update: vec![json!({ "where": { "crm.ownerName": { "eq": "dee" } }, "input": { "amount": 1 } })], ..Default::default() }).await.unwrap_err(),
        "crm",
        "crm.ownerName",
    );
    let out = nw
        .mutate("Invoice", &MutationArgs { update: vec![json!({ "where": { "number": { "eq": "A2" } }, "input": { "reports.score": 8 } })], ..Default::default() })
        .await
        .expect("an included side");
    assert_eq!(out[0]["reports.score"], json!(8));
    assert!(!out[0].contains_key("crm.ownerName"));
    let created = nw
        .mutate(
            "Invoice",
            &MutationArgs {
                create: vec![json!({ "number": "A4", "reports.category": "new" })],
                ..Default::default()
            },
        )
        .await
        .expect("create narrow");
    assert_eq!(created[0]["reports.category"], json!("new"));
    assert!(!created[0].contains_key("crm.ownerName"));

    // ----- cache tags name the side tables -------------------------------------
    let tag = if pg {
        "side:reports.billing__invoice__ext"
    } else {
        "side:reports__invoice_ext"
    };
    assert!(
        ormize::cache::read_tags(&r, "Invoice", &ListQuery::default()).contains(&tag.to_string())
    );
    assert!(
        ormize::cache::read_tags(&r, "Customer", &cq(json!({ "invoices": { "some": {} } })))
            .contains(&tag.to_string())
    );
    assert!(ormize::cache::write_tags(&r, "Customer").contains(&tag.to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn side_tables_on_sqlite() {
    let db = common::TempDb::new("side-tables");
    let pool = common::sqlite_pool(&db.0).await;
    exercise(&pool, false).await;
}

#[cfg(all(feature = "postgres", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn side_tables_on_postgres_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    exercise(&pool, true).await;
}

#[cfg(all(feature = "postgres", feature = "diesel"))]
#[tokio::test(flavor = "multi_thread")]
async fn side_tables_on_postgres_diesel() {
    let Ok(b) = std::env::var("ORMIZE_PG_B") else {
        eprintln!("ORMIZE_PG_B unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
        .await
        .expect("connect");
    exercise(&pool, true).await;
}

/// MySQL has no schemas either: unqualified side tables, as on SQLite.
/// `ORMIZE_MYSQL_A` / `ORMIZE_MYSQL_B` must be empty databases.
#[cfg(all(feature = "mysql", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn side_tables_on_mysql_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_MYSQL_A") else {
        eprintln!("ORMIZE_MYSQL_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    exercise(&pool, false).await;
}

#[cfg(all(feature = "mysql", feature = "diesel"))]
#[tokio::test(flavor = "multi_thread")]
async fn side_tables_on_mysql_diesel() {
    let Ok(b) = std::env::var("ORMIZE_MYSQL_B") else {
        eprintln!("ORMIZE_MYSQL_B unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncMysqlConnection>(&b)
            .await
            .expect("connect");
    exercise(&pool, false).await;
}

#[test]
fn side_table_ddl() {
    let r = registry(true, &Default::default());
    let side = &r.model("Invoice").unwrap().sides["reports"];
    let sql = ormize::adapter::Backend::Postgres
        .build_schema(&side.create_table())
        .sql;
    for want in [
        "CREATE TABLE IF NOT EXISTS \"reports\".\"billing__invoice__ext\"",
        "\"id\" integer NOT NULL PRIMARY KEY",
        "\"category\" varchar",
        "\"deletedAt\" timestamp",
        "\"deletionId\" varchar",
        "\"version\" integer NOT NULL DEFAULT 0",
        "REFERENCES \"billing\".\"invoices\" (\"id\") ON DELETE CASCADE",
    ] {
        assert!(sql.contains(want), "{want} in {sql}");
    }
    let crm = &r.model("Invoice").unwrap().sides["crm"];
    let sql = ormize::adapter::Backend::Postgres
        .build_schema(&crm.create_table())
        .sql;
    assert!(
        sql.contains("\"owner_name\" varchar") && !sql.contains("deletedAt"),
        "{sql}"
    );
}

#[test]
fn rls_sql_for_sides() {
    let mut defs = definitions(true);
    defs[1]["options"]["rls"] = json!({
        "enabled": true,
        "policies": { "categorised": { "for": "select", "using": { "reports.category": { "ne": "hidden" } } } }
    });
    defs[1]["options"]["sides"]["crm"]["rls"] = json!({
        "enabled": true,
        "policies": { "named": { "for": "select", "using": { "ownerName": { "ne": "" } } } }
    });
    let r = Registry::new(serde_json::from_value(defs).unwrap()).expect("registry");
    let sql = ormize::rls::ddl::generate_rls_sql(&r, &Default::default()).expect("rls sql");
    assert!(
        sql.contains("USING (EXISTS (SELECT 1 FROM \"reports\".\"billing__invoice__ext\" AS \"_rls0\" WHERE \"_rls0\".\"id\" = \"invoices\".\"id\" AND \"_rls0\".\"category\" <> 'hidden'))"),
        "{sql}"
    );
    assert!(
        sql.contains("ALTER TABLE \"crm\".\"billing__invoice__ext\" ENABLE ROW LEVEL SECURITY"),
        "{sql}"
    );
    assert!(
        sql.contains("CREATE POLICY \"billing__invoice__ext_named\" ON \"crm\".\"billing__invoice__ext\" AS PERMISSIVE FOR SELECT TO PUBLIC USING (\"billing__invoice__ext\".\"owner_name\" <> '')"),
        "{sql}"
    );
}

#[test]
fn side_declarations_are_checked() {
    let build = |f: &dyn Fn(&mut Value)| {
        let mut defs = definitions(true);
        f(&mut defs);
        Registry::new(serde_json::from_value(defs).unwrap())
    };
    let e =
        build(&|d| d[1]["options"]["sides"]["customer"] = json!({ "table": "x", "define": {} }))
            .unwrap_err();
    assert!(e.0.contains("relationship"), "{e}");
    let e =
        build(&|d| d[1]["options"]["sides"]["crm"]["define"]["id"] = json!({ "type": "INTEGER" }))
            .unwrap_err();
    assert!(e.0.contains("key"), "{e}");
    let e = build(&|d| d[2]["options"]["sides"]["crm"]["softDelete"] = json!(true)).unwrap_err();
    assert!(e.0.contains("paranoid"), "{e}");
    let e = build(&|d| d[2]["options"]["sides"]["crm"]["version"] = json!("v")).unwrap_err();
    assert!(e.0.contains("versioned"), "{e}");
    let e =
        build(&|d| d[1]["define"]["reports.category"] = json!({ "type": "STRING" })).unwrap_err();
    assert!(e.0.contains("already exists"), "{e}");
    // a model without sides serializes as before
    let plain: Definition = serde_json::from_value(json!({ "name": "P" })).unwrap();
    assert!(!serde_json::to_string(&plain).unwrap().contains("sides"));
}

/// A SeaORM entity extended with a side table runs through `TableEntity`.
#[cfg(feature = "sea-orm")]
mod sea_orm_entity {
    use super::*;
    use ormize::definition::DataType;
    use ormize::side::SideTable;

    mod gadget {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "gadgets")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub name: String,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_entity_with_a_side_table() {
        let r = ormize::Models::new()
            .model(ormize::describe::<gadget::Entity>("Gadget"))
            .extend("Gadget", |m| {
                m.side_table(
                    SideTable::new("extra", "gadget_extra")
                        .column("color", DataType::new("STRING")),
                )
            })
            .registry()
            .expect("registry");
        let db = common::TempDb::new("side-entity");
        let pool = common::sqlite_pool(&db.0).await;
        create_tables(&r, &pool, false).await;
        let w = Writer {
            registry: &r,
            backend: pool.backend(),
            conn: &*pool,
            keys: &RawKeys,
            scope: None,
            args: Value::Null,
        };
        let made = w
            .mutate(
                "Gadget",
                &MutationArgs {
                    create: vec![
                        json!({ "name": "g", "extra.color": "red" }),
                        json!({ "name": "h" }),
                    ],
                    ..Default::default()
                },
            )
            .await
            .expect("create");
        assert_eq!(made[0]["extra.color"], json!("red"));
        let reader = Reader::new(&r, pool.backend());
        let rows = list(
            &reader,
            &pool,
            "Gadget",
            ListQuery {
                where_: by("extra.color", json!({ "eq": "red" })),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(names(&rows), ["g"]);
        let rows = list(
            &reader,
            &pool,
            "Gadget",
            ListQuery {
                order: order("extra.color", false),
                where_: by("extra.color", json!({ "ne": "x" })),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(rows.len(), 1);
    }
}

/// A Diesel-described model is a `Definition`: `options.sides` works on it.
#[cfg(feature = "diesel")]
mod diesel_described {
    use super::*;

    diesel::table! {
        widgets (id) {
            id -> Integer,
            label -> Text,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_diesel_table_with_a_side_table() {
        let mut def = ormize::adapter::diesel::model::<widgets::table>("Widget");
        def.options.timestamps = false;
        def.options.sides.insert(
            "extra".into(),
            serde_json::from_value(
                json!({ "table": "widget_extra", "define": { "weight": { "type": "INTEGER" } } }),
            )
            .unwrap(),
        );
        let r = Registry::new(vec![def]).expect("registry");
        let path = common::temp_db("side-diesel");
        let pool =
            ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncSqliteConnection>(
                &path.display().to_string(),
            )
            .await
            .expect("connect");
        pool.execute(Stmt::raw(
            "CREATE TABLE widgets (id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT NOT NULL)",
        ))
        .await
        .expect("create");
        for m in r.models.values() {
            for s in m.sides.values() {
                pool.execute(pool.backend().build_schema(&s.create_table()))
                    .await
                    .expect("side");
            }
        }
        let w = Writer {
            registry: &r,
            backend: pool.backend(),
            conn: &*pool,
            keys: &RawKeys,
            scope: None,
            args: Value::Null,
        };
        w.mutate(
            "Widget",
            &MutationArgs {
                create: vec![
                    json!({ "label": "a", "extra.weight": 3 }),
                    json!({ "label": "b", "extra.weight": 9 }),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("create");
        let reader = Reader::new(&r, pool.backend());
        let rows = list(
            &reader,
            &pool,
            "Widget",
            ListQuery {
                where_: by("extra.weight", json!({ "gt": 5 })),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["label"], json!("b"));
        assert_eq!(rows[0]["extra.weight"], json!(9));
        let _ = std::fs::remove_file(path);
    }
}
