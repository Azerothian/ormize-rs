//! Writer behaviour: role-rule scopes on create, `apply` transforms, CSV
//! import results, and to-one relationship verbs.

#![cfg(all(feature = "sqlite", any(feature = "sea-orm", feature = "diesel")))]

mod common;

use std::sync::Arc;

use ormize::adapter::Pool;
use ormize::csv::upload::{CsvRequest, ImportFile, ImportPlan, PlannedRow};
use ormize::csv::{Columns, CsvCells, CsvError, CsvOperation, CsvRows, RowArgs};
use ormize::permission::{Permission, RoleBased, RoleBasedOptions, Scope, ScopeOperation};
use ormize::read::{ListQuery, Reader, Row};
use ormize::scope::ScopeCx;
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry};
use serde_json::{json, Map, Value};

fn registry(defs: Value) -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(defs).expect("definitions");
    Registry::new(defs).expect("registry")
}

async fn setup(name: &str, registry: &Registry) -> (common::TempDb, Pool) {
    let db = common::TempDb::new(name);
    let pool = common::sqlite_pool(&db.0).await;
    common::create_tables(registry, &pool).await;
    (db, pool)
}

fn writer<'a>(registry: &'a Registry, pool: &'a Pool, scope: Option<&'a ScopeCx>) -> Writer<'a> {
    Writer {
        registry,
        backend: pool.backend(),
        conn: &**pool,
        keys: &RawKeys,
        scope,
        args: Value::Null,
    }
}

async fn all(registry: &Registry, pool: &Pool, model: &str) -> Vec<Row> {
    Reader::new(registry, pool.backend())
        .list(
            &**pool,
            model,
            &ListQuery {
                order: vec![("id".into(), false)],
                ..Default::default()
            },
        )
        .await
        .expect("list")
}

fn create(input: Value) -> MutationArgs {
    MutationArgs {
        create: vec![input],
        ..Default::default()
    }
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().cloned().expect("object")
}

fn tasks() -> Registry {
    registry(json!([{
        "name": "Task",
        "define": {
            "title": { "type": "STRING" },
            "ownerId": { "type": "INTEGER" },
            "tenantId": { "type": "INTEGER" },
            "teamId": { "type": "INTEGER" }
        }
    }]))
}

fn role(rule: Value) -> Arc<dyn Permission> {
    Arc::new(RoleBased::new(
        "user",
        &json!({ "user": { "scope": { "Task": { "read": "none", "create": rule } } } }),
        RoleBasedOptions::default(),
    ))
}

#[test]
fn an_any_rule_keeps_forced_values_on_create() {
    let p = role(json!({ "any": [{ "own": "ownerId" }, { "tenant": "tenantId" }] }));
    let ctx = json!({ "user": { "id": 7, "tenantId": 3 } });
    assert_eq!(
        p.scope("Task", ScopeOperation::Create, &ctx),
        Scope::Filter {
            where_: Some(
                json!({ "or": [{ "ownerId": { "eq": 7 } }, { "tenantId": { "eq": 3 } }] })
            ),
            set: Some(obj(json!({ "ownerId": 7 }))),
        },
        "the first forcing branch is forced; the row is checked against every branch"
    );
    // a branch the principal cannot satisfy drops out: the next one is forced
    assert_eq!(
        p.scope(
            "Task",
            ScopeOperation::Create,
            &json!({ "user": { "tenantId": 3 } })
        ),
        Scope::Filter {
            where_: Some(json!({ "tenantId": { "eq": 3 } })),
            set: Some(obj(json!({ "tenantId": 3 }))),
        }
    );
    // reads are unchanged: the wheres ORed, nothing forced
    let read = RoleBased::new(
        "user",
        &json!({ "user": { "scope": { "Task": { "any": [{ "own": "ownerId" }, { "group": "teamId" }] } } } }),
        RoleBasedOptions::default(),
    );
    assert_eq!(
        read.scope(
            "Task",
            ScopeOperation::Read,
            &json!({ "user": { "id": 7, "groupIds": [1] } })
        ),
        Scope::Filter {
            where_: Some(
                json!({ "or": [{ "ownerId": { "eq": 7 } }, { "teamId": { "in": [1] } }] })
            ),
            set: None,
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_under_an_any_rule_is_never_unscoped() {
    let registry = tasks();
    let (_db, pool) = setup("any-create", &registry).await;
    let scope = ScopeCx::new(
        Some(role(
            json!({ "any": [{ "own": "ownerId" }, { "tenant": "tenantId" }] }),
        )),
        json!({ "user": { "id": 7, "tenantId": 3 } }),
    );
    let w = writer(&registry, &pool, Some(&scope));

    // nothing given: the first branch's value is forced
    let rows = w
        .mutate("Task", &create(json!({ "title": "a" })))
        .await
        .expect("create");
    assert_eq!(rows[0]["ownerId"], json!(7));

    // a value that disagrees with the forced one is a forged request
    let err = w
        .mutate("Task", &create(json!({ "title": "b", "ownerId": 8 })))
        .await
        .expect_err("forged owner");
    assert!(err.message.starts_with("Not permitted"), "{err}");

    // the client may name another tenant only if the row still satisfies a
    // branch: the forced owner does, so this is in scope
    let rows = w
        .mutate(
            "Task",
            &create(json!({ "title": "c", "ownerId": 7, "tenantId": 99 })),
        )
        .await
        .expect("create");
    assert_eq!(rows[0]["tenantId"], json!(99));
    assert_eq!(all(&registry, &pool, "Task").await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_create_is_rechecked_against_its_forced_values() {
    let mut registry = tasks();
    // a `before` that moves the row to someone else after the scope forced it
    registry.models["Task"].methods.before = Some(Arc::new(|call| {
        let mut v = call.value;
        if let Some(o) = v.as_object_mut() {
            o.insert("ownerId".into(), json!(99));
        }
        Ok(v)
    }));
    let (_db, pool) = setup("recheck", &registry).await;
    for rule in [
        json!({ "own": "ownerId" }),
        json!({ "any": [{ "own": "ownerId" }, { "tenant": "tenantId" }] }),
    ] {
        let scope = ScopeCx::new(Some(role(rule)), json!({ "user": { "id": 7 } }));
        let err = writer(&registry, &pool, Some(&scope))
            .mutate("Task", &create(json!({ "title": "a" })))
            .await
            .expect_err("escaped its scope");
        assert!(err.message.contains("outside the scope"), "{err}");
    }
    assert!(
        all(&registry, &pool, "Task").await.is_empty(),
        "rolled back"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn transforms_come_from_mutation_args_apply() {
    let mut registry = tasks();
    registry.models["Task"].methods.transforms.insert(
        "shout".into(),
        Arc::new(|call| {
            let title = call.target["title"].as_str().unwrap_or_default();
            let suffix = call.args["suffix"].as_str().unwrap_or_default();
            Ok(json!({ "title": format!("{}{suffix}", title.to_uppercase()) }))
        }),
    );
    let (_db, pool) = setup("apply", &registry).await;
    let mut w = writer(&registry, &pool, None);

    let rows = w
        .mutate(
            "Task",
            &MutationArgs {
                apply: Some(obj(json!({ "shout": true }))),
                create: vec![json!({ "title": "a" })],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(rows[0]["title"], "A");

    let rows = w
        .mutate(
            "Task",
            &MutationArgs {
                apply: Some(obj(json!({ "shout": { "suffix": "!" } }))),
                update: vec![json!({ "where": { "title": { "eq": "A" } }, "input": {} })],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(rows[0]["title"], "A!");

    // `Writer::args` is the caller's arguments only, never read for `apply`
    w.args = json!({ "apply": { "shout": true } });
    let rows = w
        .mutate("Task", &create(json!({ "title": "b" })))
        .await
        .unwrap();
    assert_eq!(rows[0]["title"], "b");
}

/// A surface for the import test: rows are planned by hand.
struct NoRows;
impl CsvRows for NoRows {
    fn check_columns(&mut self, _: &Columns) -> Result<(), CsvError> {
        Ok(())
    }
    fn to_args(&self, _: &CsvCells, _: &CsvCells) -> Result<RowArgs, CsvError> {
        Ok(RowArgs::default())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn write_import_returns_what_after_returns() {
    let mut registry = tasks();
    registry.models["Task"].methods.after = Some(Arc::new(|call| {
        let mut v = call.value;
        // `after` drops "skip" and decorates the rest
        if v["title"] == "skip" {
            return Ok(Value::Null);
        }
        if let Some(o) = v.as_object_mut() {
            o.insert("decorated".into(), json!(true));
        }
        Ok(v)
    }));
    let (_db, pool) = setup("import", &registry).await;
    let files = vec![ImportFile {
        name: "tasks.csv".into(),
        model: "Task".into(),
        op: CsvOperation::Create,
        request: CsvRequest {
            upload: Value::Null,
            keys: None,
            delimiter: None,
            apply: None,
            rows: Box::new(NoRows),
        },
    }];
    let planned = |row: usize, title: &str, label: Option<&str>| PlannedRow {
        row,
        args: RowArgs {
            input: Some(json!({ "title": title })),
            where_: None,
        },
        label: label.map(str::to_string),
    };
    let plan = ImportPlan {
        order: vec![0],
        rows: vec![vec![
            planned(1, "keep", Some("k")),
            planned(2, "skip", None),
        ]],
        prefix: "\0csv-ref:test:".into(),
    };
    let w = writer(&registry, &pool, None);
    let (results, refs) = w
        .write_import(&files, &plan, &|_, row| row["id"].clone())
        .await
        .expect("import");
    assert_eq!(results[0].len(), 1, "the row `after` dropped is gone");
    assert_eq!(results[0][0]["title"], "keep");
    assert_eq!(results[0][0]["decorated"], json!(true));
    // labels name the rows as written
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].0, "k");
    assert!(refs[0].2.get("decorated").is_none());
    assert_eq!(all(&registry, &pool, "Task").await.len(), 2, "both written");
}

fn blog() -> Registry {
    registry(json!([
        {
            "name": "Author",
            "define": { "name": { "type": "STRING" } },
            "relationships": [
                { "type": "hasOne", "model": "Bio", "name": "bio", "options": { "foreignKey": "authorId" } }
            ]
        },
        {
            "name": "Post",
            "define": { "title": { "type": "STRING" } },
            "relationships": [ { "type": "belongsTo", "model": "Author", "name": "author" } ]
        },
        {
            "name": "Bio",
            "define": { "text": { "type": "STRING" } }
        }
    ]))
}

#[tokio::test(flavor = "multi_thread")]
async fn to_one_relationships_refuse_add_and_take_remove_true() {
    let registry = blog();
    let (_db, pool) = setup("to-one", &registry).await;
    let w = writer(&registry, &pool, None);
    let update = |input: Value| MutationArgs {
        update: vec![json!({ "where": { "title": { "eq": "p" } }, "input": input })],
        ..Default::default()
    };
    w.mutate(
        "Post",
        &create(json!({ "title": "p", "author": { "create": { "name": "ann" } } })),
    )
    .await
    .unwrap();
    w.mutate("Author", &create(json!({ "name": "bob" })))
        .await
        .unwrap();
    let ann = all(&registry, &pool, "Author").await[0]["id"].clone();
    assert_eq!(all(&registry, &pool, "Post").await[0]["authorId"], ann);

    // `add` on a belongsTo: refused, nothing written (the entry rolls back)
    let err = w
        .mutate(
            "Post",
            &update(json!({ "author": { "add": { "name": { "eq": "bob" } } } })),
        )
        .await
        .expect_err("add on belongsTo");
    assert_eq!(
        err.message,
        "`add` is not available on Post.author: a belongsTo relationship takes `set` and `remove`"
    );
    assert_eq!(all(&registry, &pool, "Post").await[0]["authorId"], ann);

    // and on a hasOne
    let err = w
        .mutate(
            "Author",
            &MutationArgs {
                update: vec![json!({ "where": { "name": { "eq": "ann" } },
                                     "input": { "bio": { "add": { "text": { "eq": "x" } } } } })],
                ..Default::default()
            },
        )
        .await
        .expect_err("add on hasOne");
    assert!(err.message.contains("a hasOne relationship"), "{err}");

    // `remove` takes a boolean: a filter is refused, `false` does nothing,
    // `true` unlinks
    let err = w
        .mutate(
            "Post",
            &update(json!({ "author": { "remove": { "name": { "eq": "ann" } } } })),
        )
        .await
        .expect_err("filter remove on belongsTo");
    assert!(err.message.contains("takes true or false"), "{err}");
    w.mutate("Post", &update(json!({ "author": { "remove": false } })))
        .await
        .unwrap();
    assert_eq!(all(&registry, &pool, "Post").await[0]["authorId"], ann);
    w.mutate("Post", &update(json!({ "author": { "remove": true } })))
        .await
        .unwrap();
    assert_eq!(
        all(&registry, &pool, "Post").await[0]["authorId"],
        Value::Null
    );

    // `set` is how a to-one relationship links an existing row
    w.mutate(
        "Post",
        &update(json!({ "author": { "set": { "name": { "eq": "bob" } } } })),
    )
    .await
    .unwrap();
    let bob = all(&registry, &pool, "Author").await[1]["id"].clone();
    assert_eq!(all(&registry, &pool, "Post").await[0]["authorId"], bob);
}

fn frozen() -> Registry {
    registry(json!([
        { "name": "Author", "define": { "name": { "type": "STRING" } } },
        {
            "name": "Doc",
            "define": { "title": { "type": "STRING" }, "frozen": { "type": "BOOLEAN" } },
            "options": { "paranoid": true },
            "relationships": [ { "type": "belongsTo", "model": "Author", "name": "author" } ]
        },
        {
            "name": "Note",
            "define": { "text": { "type": "STRING" }, "frozen": { "type": "BOOLEAN" } },
            "options": { "timestamps": false }
        }
    ]))
}

async fn sql(pool: &Pool, sql: &str) {
    pool.execute(ormize::adapter::Stmt {
        sql: sql.into(),
        values: vec![],
    })
    .await
    .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Writes the database silently refuses (Postgres row-level security: the
/// row is visible but the UPDATE / DELETE matches nothing; here a trigger
/// that `RAISE(IGNORE)`s) are reported as rows outside the scope are: left
/// out of the answer, never as written.
#[tokio::test(flavor = "multi_thread")]
async fn writes_the_database_refuses_are_not_reported_as_written() {
    let registry = frozen();
    let (_db, pool) = setup("refused", &registry).await;
    for table in ["Docs", "Notes"] {
        for op in ["UPDATE", "DELETE"] {
            sql(
                &pool,
                &format!(
                    "CREATE TRIGGER \"{table}_{op}\" BEFORE {op} ON \"{table}\" \
                     WHEN OLD.frozen = 1 BEGIN SELECT RAISE(IGNORE); END"
                ),
            )
            .await;
        }
    }
    let w = writer(&registry, &pool, None);
    let docs = |rows: &[Row]| -> Vec<Value> { rows.iter().map(|r| r["title"].clone()).collect() };
    for (title, frozen) in [("open", false), ("frozen", true)] {
        w.mutate("Doc", &create(json!({ "title": title, "frozen": frozen })))
            .await
            .unwrap();
        w.mutate("Note", &create(json!({ "text": title, "frozen": frozen })))
            .await
            .unwrap();
    }
    w.mutate("Author", &create(json!({ "name": "ann" })))
        .await
        .unwrap();
    let frozen_id = all(&registry, &pool, "Doc").await[1]["id"].clone();

    // update: only the row written comes back
    let rows = w
        .mutate(
            "Doc",
            &MutationArgs {
                update: vec![json!({ "where": {}, "input": { "title": "edited" } })],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(docs(&rows), vec![json!("edited")]);
    assert_eq!(
        docs(&all(&registry, &pool, "Doc").await),
        vec![json!("edited"), json!("frozen")]
    );

    // a nested link the database refuses leaves the parent's key as it was
    let rows = w
        .mutate(
            "Doc",
            &MutationArgs {
                update: vec![json!({
                    "where": { "id": { "eq": frozen_id } },
                    "input": { "author": { "set": { "name": { "eq": "ann" } } } }
                })],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(rows[0]["authorId"], Value::Null);
    assert_eq!(
        all(&registry, &pool, "Doc").await[1]["authorId"],
        Value::Null
    );

    // CSV: a row the database refuses matched nothing
    let err = w
        .write_csv(
            "Doc",
            CsvOperation::Update,
            &[(
                1,
                RowArgs {
                    input: Some(json!({ "title": "csv" })),
                    where_: Some(json!({ "id": { "eq": frozen_id } })),
                },
            )],
            None,
        )
        .await
        .expect_err("refused CSV row");
    assert_eq!(err.code, "CSV_ROW_NO_MATCH");

    // soft delete: only the row deleted comes back
    let rows = w
        .mutate(
            "Doc",
            &MutationArgs {
                delete: vec![json!({})],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(docs(&rows), vec![json!("edited")]);
    assert_eq!(
        docs(&all(&registry, &pool, "Doc").await),
        vec![json!("frozen")]
    );

    // restore: freeze the deleted row, and it cannot come back
    sql(
        &pool,
        "UPDATE \"Docs\" SET frozen = 1 WHERE title = 'edited'",
    )
    .await;
    let rows = w
        .mutate(
            "Doc",
            &MutationArgs {
                restore: vec![json!({})],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(rows.is_empty(), "{rows:?}");
    assert_eq!(
        docs(&all(&registry, &pool, "Doc").await),
        vec![json!("frozen")]
    );

    // hard delete
    let rows = w
        .mutate(
            "Note",
            &MutationArgs {
                delete: vec![json!({})],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["text"], "open");
    let left = all(&registry, &pool, "Note").await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["text"], "frozen");
}

fn shelves() -> Registry {
    registry(json!([
        {
            "name": "Shelf",
            "define": { "name": { "type": "STRING" } },
            "relationships": [
                { "type": "hasMany", "model": "Book", "name": "books", "options": { "foreignKey": "shelfId" } },
                { "type": "hasOne", "model": "Plaque", "name": "plaque", "options": { "foreignKey": "shelfId" } }
            ]
        },
        {
            "name": "Book",
            "define": {
                "title": { "type": "STRING" },
                "shelfId": { "type": "INTEGER", "allowNull": false }
            },
            "relationships": [ { "type": "belongsTo", "model": "Shelf", "name": "shelf" } ]
        },
        {
            "name": "Plaque",
            "define": {
                "text": { "type": "STRING" },
                "shelfId": { "type": "INTEGER", "allowNull": false }
            }
        }
    ]))
}

/// A nested hasMany / hasOne create is written with its parent's key: its
/// validate and create hooks see the key (a NOT NULL foreign key passes),
/// and a hook that points the child elsewhere is pointed back, as the link
/// after the insert always did.
#[tokio::test(flavor = "multi_thread")]
async fn nested_creates_carry_the_parents_key_from_the_insert() {
    let mut registry = shelves();
    let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
    for model in ["Book", "Plaque"] {
        for hook in ["beforeValidate", "afterValidate", "beforeCreate"] {
            let seen = seen.clone();
            let name = format!("{model}.{hook}");
            registry.models[model]
                .methods
                .hooks
                .entry(hook.into())
                .or_default()
                .push(Arc::new(move |v: &mut Value| {
                    seen.lock()
                        .unwrap()
                        .push((name.clone(), v["shelfId"].clone()));
                    Ok(())
                }));
        }
    }
    // a book titled "stray" is moved to shelf 999 by its beforeCreate
    registry.models["Book"]
        .methods
        .hooks
        .entry("beforeCreate".into())
        .or_default()
        .push(Arc::new(|v: &mut Value| {
            if v["title"] == "stray" {
                v["shelfId"] = json!(999);
            }
            Ok(())
        }));
    let (_db, pool) = setup("nested-fk", &registry).await;
    let w = writer(&registry, &pool, None);
    let rows = w
        .mutate(
            "Shelf",
            &create(json!({
                "name": "oak",
                "books": { "create": [ { "title": "dune" }, { "title": "stray" } ] },
                "plaque": { "create": { "text": "est. 1999" } }
            })),
        )
        .await
        .expect("nested create");
    let oak = rows[0]["id"].clone();
    let books: Vec<Value> = all(&registry, &pool, "Book")
        .await
        .iter()
        .map(|b| json!([b["title"], b["shelfId"]]))
        .collect();
    assert_eq!(books, vec![json!(["dune", oak]), json!(["stray", oak])]);
    let plaques = all(&registry, &pool, "Plaque").await;
    assert_eq!(plaques.len(), 1);
    assert_eq!(plaques[0]["shelfId"], oak);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 9, "{seen:?}");
    for (hook, key) in &seen {
        assert_eq!(key, &oak, "{hook} saw the parent's key: {seen:?}");
    }

    // under an update too
    w.mutate(
        "Shelf",
        &MutationArgs {
            update: vec![json!({
                "where": { "id": { "eq": oak } },
                "input": { "books": { "create": [ { "title": "emma" } ] } }
            })],
            ..Default::default()
        },
    )
    .await
    .expect("nested create under an update");
    let last = all(&registry, &pool, "Book").await.pop().expect("a book");
    assert_eq!(
        (last["title"].clone(), last["shelfId"].clone()),
        (json!("emma"), oak)
    );

    // a belongsTo create makes its target first: the book is written on it
    let rows = w
        .mutate(
            "Book",
            &create(json!({ "title": "ulysses", "shelf": { "create": { "name": "pine" } } })),
        )
        .await
        .expect("belongsTo create");
    let shelves = all(&registry, &pool, "Shelf").await;
    assert_eq!(shelves.len(), 2);
    assert_eq!(shelves[1]["name"], "pine");
    assert_eq!(rows[0]["shelfId"], shelves[1]["id"]);
    let last = all(&registry, &pool, "Book").await.pop().expect("a book");
    assert_eq!(last["shelfId"], shelves[1]["id"], "stored on the new shelf");

    // no target made (an empty input creates nothing): the key stays
    // null, which the book's own validation refuses; nothing is stored
    let err = w
        .mutate(
            "Book",
            &create(json!({ "title": "x", "shelf": { "create": {} } })),
        )
        .await
        .expect_err("no shelf");
    assert_eq!(
        err.message,
        "notNull Violation: Book.shelfId cannot be null"
    );
    assert_eq!(all(&registry, &pool, "Book").await.len(), 4);
    assert_eq!(all(&registry, &pool, "Shelf").await.len(), 2);
}
