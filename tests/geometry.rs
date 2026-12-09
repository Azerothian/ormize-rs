//! PostGIS geometry columns: read and written as GeoJSON on Postgres
//! (`ORMIZE_PG_A`, and `ORMIZE_PG_B` for Diesel: databases with the
//! `postgis` extension available; skipped without them), refused anywhere
//! else.

#![cfg_attr(
    not(all(feature = "sea-orm", feature = "postgres")),
    allow(unused_imports, dead_code)
)]

use ormize::adapter::{Backend, Pool, Stmt};
use ormize::read::{ListQuery, Reader};
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry};
use serde_json::{json, Value};

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        {
            "name": "Client",
            "define": {
                "name": { "type": "STRING", "allowNull": false },
                "position": { "type": ["GEOMETRY", "POINT", 3857] },
                "area": { "type": "GEOMETRY" }
            },
            "options": { "tableName": "geo_clients" },
            "relationships": [
                { "type": "hasMany", "model": "Location", "name": "locations", "options": { "foreignKey": "clientId" } }
            ]
        },
        {
            "name": "Location",
            "define": { "position": { "type": ["GEOMETRY", "POINT", 3857] } },
            "options": { "tableName": "geo_locations", "timestamps": false },
            "relationships": [ { "type": "belongsTo", "model": "Client", "name": "client" } ]
        }
    ]))
    .expect("definitions");
    Registry::new(defs).expect("registry")
}

fn point(x: f64, y: f64) -> Value {
    json!({
        "type": "Point",
        "coordinates": [ormize::js_number(x), ormize::js_number(y)],
        "crs": { "type": "name", "properties": { "name": "EPSG:3857" } }
    })
}

#[test]
fn bad_declarations_are_refused() {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        { "name": "X", "define": { "p": { "type": ["GEOMETRY", "CIRCLE", 3857] } } }
    ]))
    .unwrap();
    let e = Registry::new(defs).expect_err("not a PostGIS kind");
    assert!(
        e.0.starts_with("`X.p`: `CIRCLE` is not a PostGIS geometry kind"),
        "{e}"
    );
}

#[test]
fn ddl_emits_the_postgis_type() {
    let r = registry();
    let e = r.model("Client").unwrap().entity.clone().unwrap();
    let t = e.0.try_create_table(Backend::Postgres).expect("postgres");
    let sql = Backend::Postgres.build_schema(&t).sql;
    assert!(sql.contains(r#""position" geometry(Point,3857)"#), "{sql}");
    assert!(
        sql.contains(r#""area" geometry,"#) || sql.contains(r#""area" geometry "#),
        "{sql}"
    );
    for b in [Backend::Sqlite, Backend::MySql] {
        let err = e.0.try_create_table(b).expect_err("not postgres");
        assert!(
            err.message
                .starts_with("`geo_clients.position` is a PostGIS geometry column: geometry columns need Postgres"),
            "{err:?}"
        );
    }
    let err = r.check_backend(Backend::Sqlite).expect_err("sqlite");
    assert_eq!(
        err.0,
        "`Client.position` is a PostGIS geometry column: geometry columns need Postgres, not SQLite"
    );
    assert!(r.check_backend(Backend::Postgres).is_ok());
}

#[cfg(all(feature = "sea-orm", feature = "sqlite"))]
#[tokio::test]
async fn other_backends_refuse_reads_and_writes() {
    let pool = ormize::adapter::sea_orm::pool(
        sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("connect"),
    );
    let r = registry();
    let writer = Writer {
        registry: &r,
        backend: pool.backend(),
        conn: &*pool,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    };
    let err = writer
        .mutate(
            "Location",
            &MutationArgs {
                create: vec![json!({ "position": point(1.0, 2.0) })],
                ..Default::default()
            },
        )
        .await
        .expect_err("sqlite");
    assert!(
        err.message
            .contains("geometry columns need Postgres, not SQLite"),
        "{err:?}"
    );
    let err = Reader::new(&r, pool.backend())
        .list(&*pool, "Location", &ListQuery::default())
        .await
        .expect_err("sqlite");
    assert!(
        err.message
            .contains("geometry columns need Postgres, not SQLite"),
        "{err:?}"
    );
}

/// A SeaORM entity with a geometry column (`ColumnType::Custom`).
#[cfg(feature = "sea-orm")]
mod site {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "geo_sites")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub name: String,
        #[sea_orm(column_type = "custom(\"geometry(Point, 3857)\")", nullable)]
        pub position: Option<Json>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[cfg(feature = "sea-orm")]
#[test]
fn seaorm_entities_declare_geometry_columns() {
    let r = ormize::Models::new()
        .model(ormize::describe::<site::Entity>("Site"))
        .registry()
        .expect("registry");
    let f = r.model("Site").unwrap().field("position").unwrap();
    assert_eq!(
        serde_json::to_value(&f.data_type).unwrap(),
        json!(["GEOMETRY", "POINT", 3857])
    );
    assert!(r.check_backend(Backend::MySql).is_err());
}

#[cfg(all(feature = "sea-orm", feature = "postgres"))]
async fn exec(pool: &Pool, sql: &str) {
    pool.execute(Stmt::raw(sql))
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

#[cfg(all(feature = "sea-orm", feature = "postgres"))]
/// The scenario on one Postgres pool; returns what it read, for comparing.
async fn scenario(pool: Pool) -> Vec<Value> {
    exec(&pool, "CREATE EXTENSION IF NOT EXISTS postgis").await;
    for t in ["geo_locations", "geo_clients", "geo_sites"] {
        exec(&pool, &format!("DROP TABLE IF EXISTS {t}")).await;
    }
    let r = registry();
    r.check_backend(Backend::Postgres).expect("postgres");
    for m in r.models.values() {
        let t = m
            .entity
            .clone()
            .unwrap()
            .0
            .try_create_table(Backend::Postgres)
            .unwrap();
        pool.execute(Backend::Postgres.build_schema(&t))
            .await
            .expect("create");
    }
    let writer = Writer {
        registry: &r,
        backend: Backend::Postgres,
        conn: &*pool,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    };
    let reader = Reader::new(&r, Backend::Postgres);
    let mut seen = Vec::new();

    // create: the GeoJSON comes back exactly as given (crs last)
    let created = writer
        .mutate(
            "Client",
            &MutationArgs {
                create: vec![
                    json!({
                        "name": "near", "position": point(153.0, -27.5),
                        "area": { "type": "Polygon", "coordinates": [[[0, 0], [1, 0], [1, 1], [0, 0]]] },
                        "locations": { "create": [ { "position": point(10.0, 20.0) } ] }
                    }),
                    // text GeoJSON, no crs: the column's SRID is applied
                    json!({ "name": "far", "position": "{\"type\":\"Point\",\"coordinates\":[5000,5000]}" }),
                    json!({ "name": "nowhere", "position": null }),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("create");
    assert_eq!(
        serde_json::to_string(&created[0]["position"]).unwrap(),
        r#"{"type":"Point","coordinates":[153,-27.5],"crs":{"type":"name","properties":{"name":"EPSG:3857"}}}"#
    );
    assert_eq!(created[1]["position"], point(5000.0, 5000.0));
    assert_eq!(created[2]["position"], Value::Null);
    // an SRID-less column keeps the value's own (none given: PostGIS's
    // default for GeoJSON, 4326)
    assert_eq!(
        created[0]["area"],
        json!({
            "type": "Polygon", "coordinates": [[[0, 0], [1, 0], [1, 1], [0, 0]]],
            "crs": { "type": "name", "properties": { "name": "EPSG:4326" } }
        })
    );
    let srid: Vec<Vec<sea_query::Value>> = pool
        .query(
            Stmt::raw("SELECT ST_SRID(position) FROM geo_clients WHERE name = 'far'"),
            &[ormize::adapter::ColumnSpec::new(
                "st_srid",
                sea_query::ColumnType::Integer,
            )],
        )
        .await
        .expect("srid");
    assert_eq!(srid[0][0], sea_query::Value::Int(Some(3857)));
    let strip = |rows: Vec<serde_json::Map<String, Value>>| {
        rows.into_iter()
            .map(|mut r| {
                r.remove("createdAt");
                r.remove("updatedAt");
                Value::Object(r)
            })
            .collect::<Vec<_>>()
    };
    seen.push(json!(strip(created)));

    // reads, withinDistance (metres in 3857), null checks
    let list = |w: Value| ListQuery {
        where_: Some(w),
        ..Default::default()
    };
    let near = reader
        .list(
            &*pool,
            "Client",
            &list(json!({ "position": { "withinDistance": { "geometry": point(150.0, -30.0), "distance": 10 } } })),
        )
        .await
        .expect("within");
    assert_eq!(near.len(), 1);
    assert_eq!(near[0]["name"], json!("near"));
    assert_eq!(near[0]["position"], point(153.0, -27.5));
    seen.push(json!(strip(near)));
    let none = reader
        .count(
            &*pool,
            "Client",
            &list(json!({ "position": { "withinDistance": { "geometry": point(150.0, -30.0), "distance": 1 } } })),
        )
        .await
        .expect("within");
    assert_eq!(none, 0);
    let nulls = reader
        .count(
            &*pool,
            "Client",
            &list(json!({ "position": { "eq": null } })),
        )
        .await
        .expect("null");
    assert_eq!(nulls, 1);
    let err = reader
        .list(
            &*pool,
            "Client",
            &list(json!({ "position": { "eq": point(1.0, 1.0) } })),
        )
        .await
        .expect_err("no equality");
    assert_eq!(
        err.message,
        "`Client.position` is a geometry column: it can only be filtered by `withinDistance` or a null check, not `eq`"
    );
    let err = reader
        .list(
            &*pool,
            "Client",
            &ListQuery {
                order: vec![("position".into(), false)],
                ..Default::default()
            },
        )
        .await
        .expect_err("no sorting");
    assert_eq!(
        err.message,
        "`Client.position` is a geometry column: it cannot be sorted"
    );

    // an eager find decodes the JOINed geometry too
    let eager = reader
        .list_eager(
            &*pool,
            "Client",
            &list(json!({ "name": { "eq": "near" } })),
            &["id".into(), "name".into()],
            &[ormize::read::EagerInclude {
                rel: "locations".into(),
                ..Default::default()
            }],
        )
        .await
        .expect("eager");
    let loc = eager[0].rows[0].1.clone().expect("a location");
    assert_eq!(loc["position"], point(10.0, 20.0));
    seen.push(json!(loc));

    // update
    let updated = writer
        .mutate(
            "Client",
            &MutationArgs {
                update: vec![json!({ "where": { "name": { "eq": "nowhere" } }, "input": { "position": point(-1.25, 2.5) } })],
                ..Default::default()
            },
        )
        .await
        .expect("update");
    assert_eq!(updated[0]["position"], point(-1.25, 2.5));
    seen.push(json!(strip(updated)));
    let err = writer
        .mutate(
            "Client",
            &MutationArgs {
                update: vec![
                    json!({ "where": { "name": { "eq": "far" } }, "input": { "position": 5 } }),
                ],
                ..Default::default()
            },
        )
        .await
        .expect_err("not GeoJSON");
    assert_eq!(
        err.message,
        "cannot store 5 in a geometry column: not GeoJSON"
    );
    seen
}

/// A SeaORM entity's geometry column through the SeaORM adapter.
#[cfg(all(feature = "sea-orm", feature = "postgres"))]
async fn seaorm_entity(pool: Pool) {
    let r = ormize::Models::new()
        .model(ormize::describe::<site::Entity>("Site"))
        .registry()
        .expect("registry");
    let e = r.model("Site").unwrap().entity.clone().unwrap();
    let t = e.0.try_create_table(Backend::Postgres).unwrap();
    let sql = Backend::Postgres.build_schema(&t);
    assert!(sql.sql.contains("geometry(Point, 3857)"), "{}", sql.sql);
    pool.execute(sql).await.expect("create");
    let writer = Writer {
        registry: &r,
        backend: Backend::Postgres,
        conn: &*pool,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    };
    let created = writer
        .mutate(
            "Site",
            &MutationArgs {
                create: vec![json!({ "name": "hq", "position": point(1.0, 2.0) })],
                ..Default::default()
            },
        )
        .await
        .expect("create");
    assert_eq!(created[0]["position"], point(1.0, 2.0));
    let rows = Reader::new(&r, Backend::Postgres)
        .list(
            &*pool,
            "Site",
            &ListQuery {
                where_: Some(json!({ "position": { "withinDistance": { "geometry": point(1.0, 3.0), "distance": 1.5 } } })),
                ..Default::default()
            },
        )
        .await
        .expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["position"], point(1.0, 2.0));
}

#[cfg(all(feature = "sea-orm", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn postgis_on_postgres() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let sea = scenario(ormize::adapter::sea_orm::pool(
        sea_orm::Database::connect(&a).await.expect("connect"),
    ))
    .await;
    seaorm_entity(ormize::adapter::sea_orm::pool(
        sea_orm::Database::connect(&a).await.expect("connect"),
    ))
    .await;
    #[cfg(feature = "diesel")]
    if let Ok(b) = std::env::var("ORMIZE_PG_B") {
        let diesel = scenario(
            ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&b)
                .await
                .expect("connect"),
        )
        .await;
        for (i, (x, y)) in sea.iter().zip(&diesel).enumerate() {
            assert_eq!(x, y, "step {i}: SeaORM and Diesel disagree on PostGIS");
        }
    }
    let _ = sea;
}
