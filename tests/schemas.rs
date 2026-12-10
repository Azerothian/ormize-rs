//! Per-model schemas (`options.schema`): every statement names the model's
//! table as `schema.table`, and a column a correlated subquery reads from
//! its parent as `schema.table.column`.
//!
//! The registry has two models whose tables share a name, `items`, in two
//! schemas (`plugin_a.items`, `o_org1.items`), linked both ways, and a
//! many-to-many through a plain join table in the source model's schema. A
//! statement that left either table unqualified would read the wrong one
//! (or none: neither schema is on the search path). The statements are
//! checked as text everywhere; they run on Postgres (`ORMIZE_PG_A` for
//! SeaORM, `ORMIZE_PG_B` for Diesel).

use ormize::adapter::Backend;
use ormize::{Definition, Registry};
use serde_json::json;
#[cfg(feature = "postgres")]
use serde_json::Value;

#[cfg(feature = "postgres")]
mod common;

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        {
            "name": "PluginItem",
            "define": { "label": { "type": "STRING" } },
            "options": { "tableName": "items", "schema": "plugin_a" },
            "relationships": [
                { "type": "hasMany", "model": "OrgItem", "name": "orgItems",
                  "options": { "foreignKey": "pluginItemId" } }
            ]
        },
        {
            "name": "OrgItem",
            "define": { "label": { "type": "STRING" } },
            "options": { "tableName": "items", "schema": "o_org1", "paranoid": true },
            "relationships": [
                { "type": "belongsTo", "model": "PluginItem", "name": "pluginItem",
                  "options": { "foreignKey": "pluginItemId" } },
                { "type": "belongsToMany", "model": "Tag", "name": "tags",
                  "options": { "through": "item_tags", "foreignKey": "itemId", "otherKey": "tagId" } }
            ]
        },
        {
            "name": "Tag",
            "define": { "name": { "type": "STRING" } },
            "options": { "tableName": "tags", "schema": "o_org1" }
        }
    ]))
    .expect("definitions");
    let mut r = Registry::new(defs).expect("registry");
    r.writable_foreign_keys();
    r
}

#[test]
fn models_carry_their_schema() {
    let r = registry();
    let m = r.model("OrgItem").expect("model");
    assert_eq!(m.schema.as_deref(), Some("o_org1"));
    let a = &m.associations["tags"];
    assert_eq!(
        a.join.as_ref().and_then(|j| j.schema.as_deref()),
        Some("o_org1"),
        "a plain join table lives in its source model's schema"
    );
    let e = m.entity.as_ref().expect("entity");
    let sql = Backend::Postgres
        .build_schema(&e.0.create_table(Backend::Postgres))
        .sql;
    assert!(
        sql.starts_with(r#"CREATE TABLE IF NOT EXISTS "o_org1"."items""#),
        "{sql}"
    );
    let join = a
        .join
        .as_ref()
        .and_then(|j| j.entity.clone())
        .expect("join");
    let sql = Backend::Postgres
        .build_schema(&join.0.create_table(Backend::Postgres))
        .sql;
    assert!(
        sql.starts_with(r#"CREATE TABLE IF NOT EXISTS "o_org1"."item_tags""#),
        "{sql}"
    );
    // a model without a schema stays unqualified
    let plain: Vec<Definition> =
        serde_json::from_value(json!([{ "name": "Plain", "define": {} }])).expect("def");
    let plain = Registry::new(plain).expect("registry");
    let e = plain.model("Plain").unwrap().entity.clone().unwrap();
    let sql = Backend::Postgres
        .build_schema(&e.0.create_table(Backend::Postgres))
        .sql;
    assert!(
        sql.starts_with(r#"CREATE TABLE IF NOT EXISTS "Plains""#),
        "{sql}"
    );
}

#[test]
fn filters_qualify_their_correlated_columns() {
    let r = registry();
    let m = r.model("PluginItem").expect("model");
    let cx = ormize::filter::FilterCtx::new(Backend::Postgres, Some(&r));
    let c = ormize::filter::condition(
        &cx,
        m,
        Some(&json!({ "orgItems": { "some": { "label": { "eq": "x" } } } })),
    )
    .expect("condition");
    let sql = sea_query::Query::select()
        .expr(sea_query::Expr::val(1))
        .from(m.table_name())
        .cond_where(c)
        .to_string(sea_query::PostgresQueryBuilder);
    assert!(sql.contains(r#"FROM "plugin_a"."items""#), "{sql}");
    assert!(sql.contains(r#"FROM "o_org1"."items" AS "_q0""#), "{sql}");
    assert!(
        sql.contains(r#""_q0"."pluginItemId" = "plugin_a"."items"."id""#),
        "{sql}"
    );

    let m = r.model("OrgItem").expect("model");
    let cx = ormize::filter::FilterCtx::new(Backend::Postgres, Some(&r));
    let c = ormize::filter::condition(
        &cx,
        m,
        Some(&json!({ "tags": { "some": { "name": { "eq": "red" } } } })),
    )
    .expect("condition");
    let sql = sea_query::Query::select()
        .expr(sea_query::Expr::val(1))
        .from(m.table_name())
        .cond_where(c)
        .to_string(sea_query::PostgresQueryBuilder);
    assert!(
        sql.contains(r#"FROM "o_org1"."item_tags" AS "_q0j""#),
        "{sql}"
    );
    assert!(sql.contains(r#"FROM "o_org1"."tags" AS "_q0""#), "{sql}");
    assert!(sql.contains(r#""o_org1"."items"."id""#), "{sql}");
}

#[test]
fn rls_ddl_names_the_models_schema() {
    let defs: Vec<Definition> = serde_json::from_value(json!([{
        "name": "Doc",
        "define": { "ownerId": { "type": "INTEGER" } },
        "options": {
            "tableName": "docs",
            "schema": "o_org1",
            "rls": { "enabled": true, "policies": {
                "own": { "using": { "ownerId": { "eq": 1 } } }
            } }
        }
    }]))
    .expect("definitions");
    let r = Registry::new(defs).expect("registry");
    let sql = ormize::rls::generate_rls_sql(&r, &Default::default()).expect("rls sql");
    assert!(
        sql.contains(r#"ALTER TABLE "o_org1"."docs" ENABLE ROW LEVEL SECURITY;"#),
        "{sql}"
    );
    assert!(sql.contains(r#"'"o_org1"."docs"'::regclass"#), "{sql}");
    assert!(
        sql.contains(r#"CREATE POLICY "docs_own" ON "o_org1"."docs""#),
        "{sql}"
    );
    assert!(!sql.contains(r#"'"docs"'::regclass"#), "{sql}");
}

/// Creates, nested writes, filters, includes, counts and links, on both
/// schemas' `items`.
#[cfg(feature = "postgres")]
async fn exercise(pool: &ormize::adapter::Pool) {
    use ormize::read::{EagerInclude, JoinCount, ListQuery, Reader, Required};
    use ormize::write::{MutationArgs, RawKeys, Writer};

    for s in ["plugin_a", "o_org1"] {
        pool.execute(ormize::adapter::Stmt::raw(format!(
            "DROP SCHEMA IF EXISTS \"{s}\" CASCADE"
        )))
        .await
        .expect("drop schema");
        pool.execute(ormize::adapter::Stmt::raw(format!("CREATE SCHEMA \"{s}\"")))
            .await
            .expect("create schema");
    }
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
    let reader = Reader::new(&r, pool.backend());
    let created = w
        .mutate(
            "PluginItem",
            &MutationArgs {
                create: vec![
                    json!({ "label": "p1", "orgItems": { "create": [{ "label": "x" }, { "label": "y" }] } }),
                    json!({ "label": "p2" }),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("create: {e}"));
    assert_eq!(created.len(), 2);
    w.mutate(
        "Tag",
        &MutationArgs {
            create: vec![json!({ "name": "red" }), json!({ "name": "blue" })],
            ..Default::default()
        },
    )
    .await
    .expect("tags");
    // a many-to-many link through the schema's join table
    w.mutate(
        "OrgItem",
        &MutationArgs {
            update: vec![json!({
                "where": { "label": { "eq": "x" } },
                "input": { "tags": { "add": { "name": { "eq": "red" } } } }
            })],
            ..Default::default()
        },
    )
    .await
    .expect("link");

    let labels = |rows: Vec<ormize::read::Row>| -> Vec<String> {
        rows.into_iter()
            .map(|r| r["label"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    let list = |model: &'static str, where_: Value| {
        let reader = &reader;
        async move {
            reader
                .list(
                    &**pool,
                    model,
                    &ListQuery {
                        where_: Some(where_.clone()),
                        order: vec![("label".into(), false)],
                        ..Default::default()
                    },
                )
                .await
                .unwrap_or_else(|e| panic!("{model} {where_}: {e}"))
        }
    };
    // quantifiers both ways across the two `items` tables
    assert_eq!(
        labels(
            list(
                "PluginItem",
                json!({ "orgItems": { "some": { "label": { "eq": "y" } } } })
            )
            .await
        ),
        ["p1"]
    );
    assert_eq!(
        labels(list("PluginItem", json!({ "orgItems": { "none": {} } })).await),
        ["p2"]
    );
    assert_eq!(
        labels(
            list(
                "OrgItem",
                json!({ "pluginItem": { "is": { "label": { "eq": "p1" } } } })
            )
            .await
        ),
        ["x", "y"]
    );
    assert_eq!(
        labels(
            list(
                "OrgItem",
                json!({ "tags": { "some": { "name": { "eq": "red" } } } })
            )
            .await
        ),
        ["x"]
    );
    // a required relationship (EXISTS)
    let rows = reader
        .list(
            &**pool,
            "PluginItem",
            &ListQuery {
                required: vec![Required {
                    relationship: "orgItems".into(),
                    where_: Some(json!({ "label": { "eq": "x" } })),
                    ..Default::default()
                }],
                ..Default::default()
            },
        )
        .await
        .expect("required");
    assert_eq!(labels(rows), ["p1"]);
    // an eager JOIN and a join count
    let eager = reader
        .list_eager(
            &**pool,
            "PluginItem",
            &ListQuery::default(),
            &["id".into(), "label".into()],
            &[EagerInclude {
                rel: "orgItems".into(),
                ..Default::default()
            }],
        )
        .await
        .expect("eager");
    let joined: Vec<&str> = eager
        .iter()
        .filter_map(|r| r.rows[0].1.as_ref())
        .filter_map(|r| r["label"].as_str())
        .collect();
    assert_eq!(joined.len(), 2, "{eager:?}");
    let n = reader
        .count_join_rows(
            &**pool,
            "PluginItem",
            &ListQuery::default(),
            &[JoinCount {
                rel: "orgItems".into(),
                ..Default::default()
            }],
        )
        .await
        .expect("join count");
    assert_eq!(n, 3, "p1 joins two, p2 one (LEFT)");

    // soft delete and restore in the org schema
    let deleted = w
        .mutate(
            "OrgItem",
            &MutationArgs {
                delete: vec![json!({ "label": { "eq": "y" } })],
                ..Default::default()
            },
        )
        .await
        .expect("delete");
    assert_eq!(deleted.len(), 1);
    let gone = reader
        .list(
            &**pool,
            "OrgItem",
            &ListQuery {
                deleted: ormize::read::Deleted::Only,
                ..Default::default()
            },
        )
        .await
        .expect("deleted");
    assert_eq!(labels(gone), ["y"]);
    assert_eq!(labels(list("OrgItem", json!({})).await), ["x"]);
    let restored = w
        .mutate(
            "OrgItem",
            &MutationArgs {
                restore: vec![json!({ "label": { "eq": "y" } })],
                ..Default::default()
            },
        )
        .await
        .expect("restore");
    assert_eq!(restored.len(), 1);
    // the rows really are in their own schemas
    let n = ormize::adapter::query_u64(
        &**pool,
        ormize::adapter::Stmt::raw(r#"SELECT COUNT(*)::BIGINT AS n FROM "o_org1"."items""#),
    )
    .await
    .expect("count");
    assert_eq!(n, 2);
    let n = ormize::adapter::query_u64(
        &**pool,
        ormize::adapter::Stmt::raw(r#"SELECT COUNT(*)::BIGINT AS n FROM "plugin_a"."items""#),
    )
    .await
    .expect("count");
    assert_eq!(n, 2);
}

#[cfg(all(feature = "postgres", feature = "sea-orm"))]
#[tokio::test(flavor = "multi_thread")]
async fn schemas_on_postgres_sea_orm() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(&a).await.expect("connect"));
    exercise(&pool).await;
}

#[cfg(all(feature = "postgres", feature = "diesel"))]
#[tokio::test(flavor = "multi_thread")]
async fn schemas_on_postgres_diesel() {
    let Ok(b) = std::env::var("ORMIZE_PG_B") else {
        eprintln!("ORMIZE_PG_B unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
        .await
        .expect("connect");
    exercise(&pool).await;
}

#[test]
fn extension_columns_alter_the_schema_table() {
    let r = registry();
    let ext = ormize::ModelExtensions::new().extend("OrgItem", |m| {
        m.column(ormize::ColumnExt::new(
            "note",
            ormize::definition::DataType::new("STRING"),
        ))
    });
    let sql = ext.alter_statements(&r, Backend::Postgres).expect("alter");
    assert_eq!(sql.len(), 1);
    assert!(
        sql[0].starts_with(r#"ALTER TABLE "o_org1"."items" ADD COLUMN "note""#),
        "{}",
        sql[0]
    );
}

#[cfg(feature = "sea-orm")]
mod scoped {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "notes", schema_name = "plugin_a")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub body: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[cfg(feature = "sea-orm")]
#[test]
fn a_sea_orm_entity_keeps_its_schema_name() {
    let r = ormize::Models::new()
        .model(ormize::describe::<scoped::Entity>("Note"))
        .registry()
        .expect("registry");
    let m = r.model("Note").expect("model");
    assert_eq!(m.schema.as_deref(), Some("plugin_a"));
    assert_eq!(m.definition.options.schema.as_deref(), Some("plugin_a"));
}
