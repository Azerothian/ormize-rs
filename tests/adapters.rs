//! The same reads and writes through each adapter, on SQLite: they must
//! agree with each other, row for row.

#![cfg(feature = "sqlite")]

use ormize::adapter::{Backend, Pool, Stmt};
use ormize::read::{ListQuery, Reader};
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry};
use serde_json::{json, Value};

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        {
            "name": "Item",
            "define": {
                "name": { "type": "STRING", "allowNull": false },
                "price": { "type": ["DECIMAL", 10, 2] },
                "active": { "type": "BOOLEAN" },
                "meta": { "type": "JSON" },
                "madeOn": { "type": "DATEONLY", "field": "made_on" }
            },
            "relationships": [
                { "type": "hasMany", "model": "Task", "name": "tasks", "options": { "foreignKey": "itemId" } },
                { "type": "belongsToMany", "model": "Tag", "name": "tags", "options": { "through": "ItemTags" } }
            ]
        },
        {
            "name": "Task",
            "define": {
                "title": { "type": "STRING", "allowNull": false },
                "done": { "type": "BOOLEAN" },
                "weight": { "type": "DOUBLE" }
            },
            "relationships": [ { "type": "belongsTo", "model": "Item", "name": "item" } ]
        },
        {
            "name": "Tag",
            "define": { "label": { "type": "STRING", "allowNull": false } },
            "options": { "timestamps": false }
        },
        {
            "name": "Shelf",
            "define": { "name": { "type": "STRING", "allowNull": false } },
            "relationships": [
                { "type": "hasMany", "model": "Book", "name": "books", "options": { "foreignKey": "shelfId" } },
                { "type": "hasOne", "model": "Plaque", "name": "plaque", "options": { "foreignKey": "shelfId" } },
                { "type": "belongsToMany", "model": "Genre", "name": "genres", "options": { "through": "ShelfGenres" } }
            ]
        },
        {
            "name": "Book",
            "define": {
                "title": { "type": "STRING", "allowNull": false },
                "shelfId": { "type": "INTEGER", "allowNull": false }
            },
            "relationships": [ { "type": "belongsTo", "model": "Shelf", "name": "shelf" } ]
        },
        {
            "name": "Plaque",
            "define": {
                "text": { "type": "STRING", "allowNull": false },
                "shelfId": { "type": "INTEGER", "allowNull": false }
            }
        },
        {
            "name": "Genre",
            "define": { "label": { "type": "STRING", "allowNull": false } },
            "options": { "timestamps": false }
        }
    ]))
    .expect("definitions");
    Registry::new(defs).expect("registry")
}

async fn create_tables(registry: &Registry, pool: &Pool) {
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

fn strip_times(mut rows: Vec<Value>) -> Vec<Value> {
    for r in &mut rows {
        if let Some(o) = r.as_object_mut() {
            o.remove("createdAt");
            o.remove("updatedAt");
        }
    }
    rows
}

/// Run the scenario on `pool`; returns everything it read, for comparing.
async fn scenario(pool: Pool) -> Vec<Value> {
    let registry = registry();
    create_tables(&registry, &pool).await;
    let backend = pool.backend();
    let writer = Writer {
        registry: &registry,
        backend,
        conn: &*pool,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    };
    let reader = Reader::new(&registry, backend);
    let mut seen = Vec::new();

    // creates, with nested creates
    let created = writer
        .mutate(
            "Tag",
            &MutationArgs {
                create: vec![json!({ "label": "red" }), json!({ "label": "blue" })],
                ..Default::default()
            },
        )
        .await
        .expect("create tags");
    seen.push(json!(created));
    let created = writer
        .mutate(
            "Item",
            &MutationArgs {
                create: vec![
                    json!({
                        "name": "Lamp", "price": "12.50", "active": true,
                        "meta": { "watts": 40 }, "madeOn": "2024-02-29",
                        "tasks": { "create": [ { "title": "wire", "weight": 0.25 }, { "title": "bulb", "done": true } ] },
                        "tags": { "add": [ { "id": { "eq": 1 } }, { "id": { "eq": 2 } } ] }
                    }),
                    json!({ "name": "Desk", "price": "99.99", "active": false }),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("create items");
    seen.push(json!(strip_times(
        created.into_iter().map(Value::Object).collect()
    )));

    // a failing entry rolls back as a whole: the item and its nested task
    let err = writer
        .mutate(
            "Item",
            &MutationArgs {
                create: vec![json!({
                    "name": "Broken",
                    "tasks": { "create": [ { "title": null } ] }
                })],
                ..Default::default()
            },
        )
        .await
        .expect_err("a task without a title");
    seen.push(json!(err.message));
    let n = reader
        .count(&*pool, "Item", &ListQuery::default())
        .await
        .expect("count");
    assert_eq!(n, 2, "the failed entry left nothing behind");

    // nested creates into NOT NULL foreign keys: each child is written
    // with its parent's key (hasMany, hasOne), a belongsToMany's target
    // through its join row; under a create and under an update
    let shelves = writer
        .mutate(
            "Shelf",
            &MutationArgs {
                create: vec![json!({
                    "name": "Oak",
                    "books": { "create": [ { "title": "Dune" }, { "title": "Emma" } ] },
                    "plaque": { "create": { "text": "est. 1999" } },
                    "genres": { "create": [ { "label": "sf" } ] }
                })],
                ..Default::default()
            },
        )
        .await
        .expect("nested creates under a create");
    let oak = shelves[0]["id"].clone();
    assert!(!oak.is_null());
    let updated = writer
        .mutate(
            "Shelf",
            &MutationArgs {
                update: vec![json!({
                    "where": { "id": { "eq": oak } },
                    "input": { "books": { "create": [ { "title": "Ulysses" } ] } }
                })],
                ..Default::default()
            },
        )
        .await
        .expect("nested creates under an update");
    assert_eq!(updated.len(), 1);
    // a belongsTo create: the shelf first, the book written on it
    let made = writer
        .mutate(
            "Book",
            &MutationArgs {
                create: vec![json!({ "title": "Kim", "shelf": { "create": { "name": "Elm" } } })],
                ..Default::default()
            },
        )
        .await
        .expect("a belongsTo create");
    let elm = made[0]["shelfId"].clone();
    assert!(!elm.is_null() && elm != oak, "{made:?}");
    let ordered = ListQuery {
        order: vec![("id".into(), false)],
        ..Default::default()
    };
    let books = reader.list(&*pool, "Book", &ordered).await.expect("books");
    let stored: Vec<Value> = books
        .iter()
        .map(|b| json!([b["title"], b["shelfId"]]))
        .collect();
    assert_eq!(
        stored,
        vec![
            json!(["Dune", oak]),
            json!(["Emma", oak]),
            json!(["Ulysses", oak]),
            json!(["Kim", elm])
        ],
        "every book stored on its shelf"
    );
    let plaques = reader
        .list(&*pool, "Plaque", &ordered)
        .await
        .expect("plaques");
    assert_eq!(plaques.len(), 1);
    assert_eq!(plaques[0]["shelfId"], oak, "the plaque stored on its shelf");
    let linked = reader
        .count(
            &*pool,
            "Shelf",
            &ListQuery {
                where_: Some(json!({ "id": { "eq": oak }, "genres": { "some": { "label": { "eq": "sf" } } } })),
                ..Default::default()
            },
        )
        .await
        .expect("count through ShelfGenres");
    assert_eq!(linked, 1, "the genre created and linked");
    seen.push(json!([stored, plaques[0]["text"], linked]));
    // a child that fails its own validation still fails the whole entry,
    // with its own field named, and leaves nothing behind
    let err = writer
        .mutate(
            "Shelf",
            &MutationArgs {
                create: vec![json!({
                    "name": "Pine",
                    "books": { "create": [ { "title": null } ] }
                })],
                ..Default::default()
            },
        )
        .await
        .expect_err("a book without a title");
    assert_eq!(err.message, "notNull Violation: Book.title cannot be null");
    seen.push(json!(err.message));
    assert_eq!(
        reader
            .count(&*pool, "Shelf", &ListQuery::default())
            .await
            .expect("count"),
        2,
        "the failed shelf left nothing behind"
    );
    assert_eq!(
        reader
            .count(&*pool, "Book", &ListQuery::default())
            .await
            .expect("count"),
        4
    );

    // filters, ordering, paging
    let q = ListQuery {
        where_: Some(json!({ "price": { "gte": "10.00" }, "active": { "ne": null } })),
        order: vec![("price".into(), true)],
        ..Default::default()
    };
    let rows = reader.list(&*pool, "Item", &q).await.expect("list");
    assert_eq!(rows.len(), 2);
    seen.push(json!(strip_times(
        rows.into_iter().map(Value::Object).collect()
    )));
    let q = ListQuery {
        where_: Some(json!({ "done": { "not": true } })),
        limit: Some(1),
        offset: Some(0),
        ..Default::default()
    };
    let rows = reader.list(&*pool, "Task", &q).await.expect("list tasks");
    seen.push(json!(strip_times(
        rows.into_iter().map(Value::Object).collect()
    )));
    let tagged = reader
        .count(
            &*pool,
            "Item",
            &ListQuery {
                where_: Some(json!({ "tags": { "some": { "label": { "eq": "blue" } } } })),
                ..Default::default()
            },
        )
        .await
        .expect("count through the join table");
    seen.push(json!(tagged));

    // an eager find: items LEFT JOIN their tasks (Desk has none)
    let eager = reader
        .list_eager(
            &*pool,
            "Item",
            &ListQuery {
                order: vec![("id".into(), false)],
                ..Default::default()
            },
            &["id".into(), "name".into()],
            &[ormize::read::EagerInclude {
                rel: "tasks".into(),
                ..Default::default()
            }],
        )
        .await
        .expect("eager");
    let eager: Vec<Value> = eager
        .into_iter()
        .map(|r| {
            let tasks: Vec<Value> = r
                .rows
                .into_iter()
                .map(|(path, row)| {
                    json!([path, row.map(|t| json!([t["id"], t["title"], t["itemId"]]))])
                })
                .collect();
            json!([r.root_key, tasks])
        })
        .collect();
    assert_eq!(eager.len(), 3, "two tasks under Lamp, none under Desk");
    assert_eq!(eager[2], json!([2, [["tasks", null]]]));
    seen.push(json!(eager));

    // update and delete
    let updated = writer
        .mutate(
            "Item",
            &MutationArgs {
                update: vec![json!({ "where": { "name": { "eq": "Desk" } }, "input": { "active": true, "price": "80" } })],
                ..Default::default()
            },
        )
        .await
        .expect("update");
    seen.push(json!(strip_times(
        updated.into_iter().map(Value::Object).collect()
    )));
    let deleted = writer
        .mutate(
            "Task",
            &MutationArgs {
                delete: vec![json!({ "title": { "eq": "bulb" } })],
                ..Default::default()
            },
        )
        .await
        .expect("delete");
    seen.push(json!(strip_times(
        deleted.into_iter().map(Value::Object).collect()
    )));
    seen.push(json!(reader
        .count(&*pool, "Task", &ListQuery::default())
        .await
        .expect("count")));

    // savepoints: an inner rollback leaves the outer transaction going
    let outer = pool.begin().await.expect("begin");
    let inner = outer.begin().await.expect("savepoint");
    inner
        .execute(insert_tag(backend, "gone"))
        .await
        .expect("insert");
    inner.rollback().await.expect("rollback");
    drop(inner);
    let inner = outer.begin().await.expect("savepoint");
    inner
        .execute(insert_tag(backend, "kept"))
        .await
        .expect("insert");
    inner.commit().await.expect("release");
    drop(inner);
    // dropped uncommitted: rolled back
    {
        let dropped = outer.begin().await.expect("savepoint");
        dropped
            .execute(insert_tag(backend, "dropped"))
            .await
            .expect("insert");
    }
    // deeply nested dropped savepoints: both rolled back before outer commits
    {
        let mid = outer.begin().await.expect("savepoint");
        mid.execute(insert_tag(backend, "dropped-mid"))
            .await
            .expect("insert");
        let deep = mid.begin().await.expect("nested savepoint");
        deep.execute(insert_tag(backend, "dropped-deep"))
            .await
            .expect("insert");
    }
    outer.commit().await.expect("commit");
    // top-level transaction dropped uncommitted: rolled back cleanly
    {
        let abandoned = pool.begin().await.expect("begin abandoned");
        abandoned
            .execute(insert_tag(backend, "abandoned"))
            .await
            .expect("insert");
    }
    let tags = reader
        .list(
            &*pool,
            "Tag",
            &ListQuery {
                order: vec![("id".into(), false)],
                ..Default::default()
            },
        )
        .await
        .expect("tags");
    let labels: Vec<Value> = tags.iter().map(|t| t["label"].clone()).collect();
    assert_eq!(labels, vec![json!("red"), json!("blue"), json!("kept")]);
    seen.push(json!(labels));

    assert!(
        outer.execute(Stmt::raw("SELECT 1")).await.is_err(),
        "a finished transaction refuses statements"
    );
    seen
}

fn insert_tag(backend: Backend, label: &str) -> Stmt {
    use sea_query::{Alias, Query};
    backend.build(
        Query::insert()
            .into_table(Alias::new("Tags"))
            .columns([Alias::new("label")])
            .values_panic([label.into()]),
    )
}

fn temp_db(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("ormize-{name}-{}-{nanos}.db", std::process::id()))
}

#[cfg(feature = "sea-orm")]
async fn sea_orm_pool(path: &std::path::Path) -> Pool {
    let conn = sea_orm::Database::connect(format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .expect("connect");
    ormize::adapter::sea_orm::pool(conn)
}

#[cfg(feature = "diesel")]
async fn diesel_pool(path: &std::path::Path) -> Pool {
    ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncSqliteConnection>(
        &path.display().to_string(),
    )
    .await
    .expect("connect")
}

#[cfg(feature = "sea-orm")]
#[tokio::test(flavor = "multi_thread")]
async fn sea_orm_adapter() {
    let path = temp_db("sea");
    let pool = sea_orm_pool(&path).await;
    assert_eq!(pool.backend(), Backend::Sqlite);
    let seen = scenario(pool).await;
    assert_eq!(
        seen[1][0]["price"],
        json!(12.5),
        "SQLite DECIMAL as the JS driver reads it"
    );
    assert_eq!(seen[1][0]["madeOn"], json!("2024-02-29"));
    let _ = std::fs::remove_file(path);
}

#[cfg(feature = "diesel")]
#[tokio::test(flavor = "multi_thread")]
async fn diesel_adapter() {
    let path = temp_db("diesel");
    let seen = scenario(diesel_pool(&path).await).await;
    assert_eq!(seen[1][0]["price"], json!(12.5));
    let _ = std::fs::remove_file(path);
}

/// `ORMIZE_PG_A` / `ORMIZE_PG_B`: two empty Postgres databases (skipped
/// without them).
#[cfg(all(feature = "sea-orm", feature = "diesel", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn adapters_agree_on_postgres() {
    let (Ok(a), Ok(b)) = (std::env::var("ORMIZE_PG_A"), std::env::var("ORMIZE_PG_B")) else {
        eprintln!("ORMIZE_PG_A / ORMIZE_PG_B unset: skipped");
        return;
    };
    let sea = scenario(ormize::adapter::sea_orm::pool(
        sea_orm::Database::connect(a).await.expect("connect"),
    ))
    .await;
    let diesel = scenario(
        ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
            .await
            .expect("connect"),
    )
    .await;
    for (i, (x, y)) in sea.iter().zip(&diesel).enumerate() {
        assert_eq!(x, y, "step {i}: SeaORM and Diesel disagree on Postgres");
    }
    assert_eq!(
        sea[1][0]["price"],
        json!("12.50"),
        "Postgres DECIMAL as `pg` reads it"
    );
    assert_eq!(sea[1][0]["meta"], json!({ "watts": 40 }));
}

/// `ORMIZE_PG_B`: verify RLS `SET LOCAL ROLE` / `set_config` on the async
/// Diesel Postgres adapter (skipped without it).
#[cfg(all(feature = "diesel", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn diesel_rls_transaction_on_postgres() {
    let Ok(b) = std::env::var("ORMIZE_PG_B") else {
        eprintln!("ORMIZE_PG_B unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
        .await
        .expect("connect");
    pool.execute(Stmt::raw(
        "DO $$ BEGIN CREATE ROLE ormize_rls_test; EXCEPTION WHEN duplicate_object THEN NULL; END $$",
    ))
    .await
    .expect("create role");
    let cfg = ormize::rls::runtime::RlsConfig {
        role: std::sync::Arc::new(|_| Some("ormize_rls_test".into())),
        settings: std::sync::Arc::new(|ctx| {
            vec![("app.tenant_id".into(), ctx["tenant"].clone().into())]
        }),
        soft_delete_flag: Some("app.allow_soft_delete".into()),
    };
    let txn = cfg
        .begin(&*pool, &json!({ "tenant": "acme" }))
        .await
        .expect("rls begin");
    let rows = txn
        .query(
            Stmt::raw(
                "SELECT current_user::text AS u, current_setting('app.tenant_id', true) AS v",
            ),
            &[
                ormize::adapter::ColumnSpec::new("u", sea_query::ColumnType::Text),
                ormize::adapter::ColumnSpec::new("v", sea_query::ColumnType::Text),
            ],
        )
        .await
        .expect("read role and setting");
    assert_eq!(
        rows[0][0],
        sea_query::Value::String(Some("ormize_rls_test".into()))
    );
    assert_eq!(rows[0][1], sea_query::Value::String(Some("acme".into())));
    txn.commit().await.expect("commit");
    // transaction-scoped: gone after commit
    let rows = pool
        .query(
            Stmt::raw(
                "SELECT current_user::text AS u, current_setting('app.tenant_id', true) AS v",
            ),
            &[
                ormize::adapter::ColumnSpec::new("u", sea_query::ColumnType::Text),
                ormize::adapter::ColumnSpec::new("v", sea_query::ColumnType::Text),
            ],
        )
        .await
        .expect("read setting outside txn");
    assert_ne!(
        rows[0][0],
        sea_query::Value::String(Some("ormize_rls_test".into()))
    );
    let cleared = match &rows[0][1] {
        sea_query::Value::String(None) => true,
        sea_query::Value::String(Some(s)) => s.is_empty(),
        _ => false,
    };
    assert!(
        cleared,
        "expected empty/null setting outside txn, got {:?}",
        rows[0][1]
    );
}

/// `ORMIZE_MYSQL_A` / `ORMIZE_MYSQL_B`: two empty MySQL databases (skipped
/// without them).
#[cfg(all(feature = "sea-orm", feature = "diesel", feature = "mysql"))]
#[tokio::test(flavor = "multi_thread")]
async fn adapters_agree_on_mysql() {
    let (Ok(a), Ok(b)) = (
        std::env::var("ORMIZE_MYSQL_A"),
        std::env::var("ORMIZE_MYSQL_B"),
    ) else {
        eprintln!("ORMIZE_MYSQL_A / ORMIZE_MYSQL_B unset: skipped");
        return;
    };
    let sea = scenario(ormize::adapter::sea_orm::pool(
        sea_orm::Database::connect(a).await.expect("connect"),
    ))
    .await;
    let diesel = scenario(
        ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncMysqlConnection>(&b)
            .await
            .expect("connect"),
    )
    .await;
    for (i, (x, y)) in sea.iter().zip(&diesel).enumerate() {
        assert_eq!(x, y, "step {i}: SeaORM and Diesel disagree on MySQL");
    }
    assert_eq!(
        sea[1][0]["price"],
        json!("12.50"),
        "MySQL DECIMAL as `mysql2` reads it"
    );
}

#[cfg(all(feature = "sea-orm", feature = "diesel"))]
#[tokio::test(flavor = "multi_thread")]
async fn adapters_agree() {
    let (a, b) = (temp_db("agree-sea"), temp_db("agree-diesel"));
    let sea = scenario(sea_orm_pool(&a).await).await;
    let diesel = scenario(diesel_pool(&b).await).await;
    for (i, (x, y)) in sea.iter().zip(&diesel).enumerate() {
        assert_eq!(x, y, "step {i}: SeaORM and Diesel disagree");
    }
    assert_eq!(sea.len(), diesel.len());
    let _ = std::fs::remove_file(a);
    let _ = std::fs::remove_file(b);
}

#[cfg(feature = "diesel")]
mod diesel_tables {
    use super::*;

    diesel::table! {
        shop_items (id) {
            id -> Integer,
            item_name -> Text,
            price -> Nullable<Double>,
            created_at -> Timestamp,
            updated_at -> Timestamp,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_diesel_table_as_a_model() {
        let def = ormize::adapter::diesel::model::<shop_items::table>("ShopItem");
        assert_eq!(def.options.table_name.as_deref(), Some("shop_items"));
        assert!(def.options.timestamps);
        let f = &def.define["itemName"];
        assert_eq!(f.field.as_deref(), Some("item_name"));
        assert_eq!(f.allow_null, Some(false));
        assert!(def.define["id"].primary_key && def.define["id"].auto_increment);
        assert_eq!(def.define["price"].allow_null, Some(true));

        let registry = Registry::new(vec![def]).expect("registry");
        let path = temp_db("diesel-table");
        let pool = diesel_pool(&path).await;
        pool.execute(Stmt::raw(
            "CREATE TABLE shop_items (id INTEGER PRIMARY KEY AUTOINCREMENT, item_name TEXT NOT NULL, \
             price DOUBLE, created_at TEXT NOT NULL, updated_at TEXT NOT NULL)",
        ))
        .await
        .expect("create");
        let writer = Writer {
            registry: &registry,
            backend: pool.backend(),
            conn: &*pool,
            keys: &RawKeys,
            scope: None,
            args: Value::Null,
        };
        let rows = writer
            .mutate(
                "ShopItem",
                &MutationArgs {
                    create: vec![json!({ "itemName": "Kettle", "price": 30.5 })],
                    ..Default::default()
                },
            )
            .await
            .expect("create");
        assert_eq!(rows[0]["itemName"], json!("Kettle"));
        assert_eq!(rows[0]["id"], json!(1));
        assert!(rows[0]["createdAt"].is_string());
        let found = Reader::new(&registry, pool.backend())
            .list(
                &*pool,
                "ShopItem",
                &ListQuery {
                    where_: Some(json!({ "itemName": { "like": "Ket%" } })),
                    ..Default::default()
                },
            )
            .await
            .expect("list");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["price"], json!(30.5));
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(feature = "sea-orm")]
mod sea_orm_entities {
    use super::*;

    mod widget {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
        #[sea_orm(table_name = "widgets")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub name: String,
            pub price: Option<Decimal>,
            pub created_at: TimeDateTime,
            pub updated_at: TimeDateTime,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    fn registry() -> Registry {
        ormize::Models::new()
            .model(ormize::describe::<widget::Entity>("Widget"))
            .registry()
            .expect("registry")
    }

    async fn widgets(registry: &Registry, pool: &Pool) -> Vec<Value> {
        Reader::new(registry, pool.backend())
            .list(&**pool, "Widget", &ListQuery::default())
            .await
            .expect("list")
            .into_iter()
            .map(|r| json!({ "name": r["name"], "price": r["price"] }))
            .collect()
    }

    /// A model described from a SeaORM entity runs through the entity's own
    /// queries, on the pool and inside transactions.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_entity_on_the_sea_orm_adapter() {
        let registry = registry();
        let path = temp_db("sea-entity");
        let pool = sea_orm_pool(&path).await;
        let entity = registry.model("Widget").unwrap().entity.clone().unwrap();
        pool.execute(
            pool.backend()
                .build_schema(&entity.0.create_table(pool.backend())),
        )
        .await
        .expect("create");
        let writer = Writer {
            registry: &registry,
            backend: pool.backend(),
            conn: &*pool,
            keys: &RawKeys,
            scope: None,
            args: Value::Null,
        };
        let rows = writer
            .mutate(
                "Widget",
                &MutationArgs {
                    create: vec![
                        json!({ "name": "cog", "price": "1.25" }),
                        json!({ "name": "gear" }),
                    ],
                    ..Default::default()
                },
            )
            .await
            .expect("create");
        assert_eq!(rows.len(), 2);
        assert!(rows[0]["createdAt"].is_string());
        let err = writer
            .mutate(
                "Widget",
                &MutationArgs {
                    create: vec![json!({ "name": null, "price": "2" })],
                    ..Default::default()
                },
            )
            .await
            .expect_err("no name");
        assert!(err.message.contains("cannot be null"), "{}", err.message);
        writer
            .mutate(
                "Widget",
                &MutationArgs {
                    update: vec![json!({ "where": { "name": { "eq": "gear" } }, "input": { "price": "3.5" } })],
                    delete: vec![json!({ "name": { "eq": "cog" } })],
                    ..Default::default()
                },
            )
            .await
            .expect("update and delete");
        assert_eq!(
            widgets(&registry, &pool).await,
            vec![json!({ "name": "gear", "price": 3.5 })]
        );

        let eager = Reader::new(&registry, pool.backend())
            .list_eager(&*pool, "Widget", &ListQuery::default(), &["id".into()], &[])
            .await
            .expect("eager");
        assert_eq!(eager.len(), 1);
        assert!(eager[0].root_key.is_number());

        // inside a transaction: rolled back, nothing stays
        let txn = pool.begin().await.expect("begin");
        Writer {
            conn: txn.connection(),
            ..writer
        }
        .create(txn.connection(), "Widget", &json!({ "name": "temp" }), None)
        .await
        .expect("create in a transaction");
        txn.rollback().await.expect("rollback");
        assert_eq!(widgets(&registry, &pool).await.len(), 1);
        let _ = std::fs::remove_file(path);
    }

    /// A SeaORM entity needs SeaORM: on another adapter it fails cleanly.
    #[cfg(feature = "diesel")]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_entity_on_another_adapter_is_refused() {
        let registry = registry();
        let path = temp_db("sea-entity-diesel");
        let pool = diesel_pool(&path).await;
        let err = Reader::new(&registry, pool.backend())
            .list(&*pool, "Widget", &ListQuery::default())
            .await
            .expect_err("refused");
        assert!(
            err.message.contains("needs the SeaORM adapter"),
            "{}",
            err.message
        );
        let _ = std::fs::remove_file(path);
    }
}
