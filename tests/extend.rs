//! Integration tests for composable model extensions (`ModelExtensions`,
//! `ModelExtension`, `ColumnExt`, `ExtendedEntity`, `Models::extend`,
//! `Registry::apply_extensions`, `alter_statements`, `apply_columns`).

#![cfg(all(feature = "sqlite", any(feature = "sea-orm", feature = "diesel")))]

mod common;

use std::sync::Arc;

use ormize::adapter::{Backend, Pool};
use ormize::definition::{DataType, ExposedMethod, MethodType};
use ormize::geometry::Geometry;
use ormize::model::MethodCall;
use ormize::read::{EagerInclude, ListQuery, Reader, Row};
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{ColumnExt, Definition, ModelExtensions, Registry};
use serde_json::{json, Map, Value};

fn registry_from_json(defs: Value) -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(defs).expect("definitions");
    Registry::new(defs).expect("registry")
}

fn writer<'a>(registry: &'a Registry, pool: &'a Pool) -> Writer<'a> {
    Writer {
        registry,
        backend: pool.backend(),
        conn: &**pool,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    }
}

fn create_one(input: Value) -> MutationArgs {
    MutationArgs {
        create: vec![input],
        ..Default::default()
    }
}

async fn related(
    reader: &Reader<'_>,
    pool: &Pool,
    parent_model: &str,
    rel: &str,
    parent_row: &Row,
) -> Vec<Row> {
    let parent = reader.model(parent_model).expect("parent model");
    let target = &parent.associations[rel].target;
    let Some(cond) = reader
        .related_condition(parent, rel, parent_row)
        .expect("related condition")
    else {
        return vec![];
    };
    reader
        .list(
            &**pool,
            target,
            &ListQuery {
                extra: Some(cond),
                order: vec![("id".into(), false)],
                ..Default::default()
            },
        )
        .await
        .expect("related list")
}

fn base_definitions() -> Value {
    json!([
        {
            "name": "User",
            "options": { "timestamps": false, "tableName": "users", "freezeTableName": true },
            "define": {
                "userName": { "type": "STRING", "field": "user_name", "allowNull": false },
                "disabled": { "type": "BOOLEAN", "allowNull": false, "defaultValue": false }
            }
        },
        {
            "name": "Booking",
            "options": { "timestamps": false, "tableName": "bookings", "freezeTableName": true },
            "define": {
                "title": { "type": "STRING", "allowNull": false },
                "userId": { "type": "INTEGER", "field": "user_id", "allowNull": false }
            }
        },
        {
            "name": "Book",
            "options": { "timestamps": false, "tableName": "books", "freezeTableName": true },
            "define": {
                "title": { "type": "STRING", "allowNull": false },
                "internalCode": { "type": "STRING", "field": "internal_code", "allowNull": true }
            }
        },
        {
            "name": "Review",
            "options": { "timestamps": false, "tableName": "reviews", "freezeTableName": true },
            "define": {
                "body": { "type": "STRING", "allowNull": false },
                "bookId": { "type": "INTEGER", "field": "book_id", "allowNull": false }
            }
        },
        {
            "name": "Profile",
            "options": { "timestamps": false, "tableName": "profiles", "freezeTableName": true },
            "define": {
                "headline": { "type": "STRING", "allowNull": false },
                "userId": { "type": "INTEGER", "field": "user_id", "allowNull": false }
            }
        },
        {
            "name": "Tag",
            "options": { "timestamps": false, "tableName": "tags", "freezeTableName": true },
            "define": {
                "label": { "type": "STRING", "allowNull": false }
            }
        }
    ])
}

#[tokio::test(flavor = "multi_thread")]
async fn definition_registry_multiple_extensions_and_apply_columns() {
    let base_reg = registry_from_json(base_definitions());
    let _tmp = common::TempDb::new("extend-def");
    let pool = common::sqlite_pool(&_tmp.0).await;

    // Create only the base tables (no extension columns yet).
    common::create_tables(&base_reg, &pool).await;

    // Build composable extensions across multiple `.extend(...)` calls for the same model.
    let ext = ModelExtensions::new()
        .extend("User", |m| {
            m.column(
                ColumnExt::new("is_booking_target", DataType::new("BOOLEAN"))
                    .not_null()
                    .default(json!(false))
                    .description("Whether this user accepts bookings"),
            )
            .has_many("bookings", "Booking", "userId")
            .has_one("profile", "Profile", "userId")
        })
        .extend("User", |m| {
            m.column(ColumnExt::new("bio", DataType::new("TEXT")).description("Short biography"))
                .hook("beforeValidate", |v| {
                    if let Some(bio) = v.get("bio").and_then(Value::as_str) {
                        v["bio"] = Value::String(bio.trim().to_string());
                    }
                    Ok(())
                })
                .comment("Application user")
        })
        .extend("Booking", |m| {
            m.belongs_to("user", "User", "userId").writable("userId")
        })
        .extend("Book", |m| {
            m.column(
                ColumnExt::new("rating_avg", DataType::new("INTEGER"))
                    .deprecated("Use ratingScore instead"),
            )
            .has_many("reviews", "Review", "bookId")
            .belongs_to_many("tags", "Tag", "book_tags", "book_id", "tag_id")
            .ignore("internalCode")
            .comment("A catalog book")
            .class_method(
                "featuredCount",
                ExposedMethod::returns(MethodType::gql("Int!")),
                |_call| async { Ok(json!(42)) },
            )
            .class_mutation(
                "rebuildIndex",
                ExposedMethod::returns(MethodType::gql("Boolean!")),
                |_call| async { Ok(json!(true)) },
            )
            .instance_method(
                "summary",
                ExposedMethod::returns(MethodType::gql("String!")),
                |call| async move {
                    let title = call
                        .row
                        .as_ref()
                        .and_then(|r| r.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Ok(json!(format!("Book: {title}")))
                },
            )
            .instance_mutation(
                "archive",
                ExposedMethod::returns(MethodType::gql("Boolean!")),
                |_call| async { Ok(json!(true)) },
            )
            .transform(
                "stampRating",
                ExposedMethod::returns(MethodType::gql("Boolean")),
                |call| {
                    let v = call.args.get("value").cloned().unwrap_or(json!(5));
                    Ok(json!({ "ratingAvg": v }))
                },
            )
        })
        .extend("Review", |m| {
            m.belongs_to("book", "Book", "bookId").writable("bookId")
        })
        .extend("Profile", |m| m.writable("userId"));

    let mut reg = base_reg.clone();
    reg.apply_extensions(&ext).expect("apply extensions");

    // Apply missing columns to existing tables via catalog check + ALTER TABLE.
    assert_eq!(ext.apply_columns(&*pool, &reg).await.unwrap(), 3);
    // Re-running is a no-op (zero locks, zero ALTER TABLE statements).
    assert_eq!(ext.apply_columns(&*pool, &reg).await.unwrap(), 0);

    // Adding a fourth column later only alters the missing column.
    let extra = ModelExtensions::new().extend("Book", |m| {
        m.column(ColumnExt::new("subtitle", DataType::new("STRING")))
    });
    reg.apply_extensions(&extra).expect("apply extra");
    assert_eq!(extra.apply_columns(&*pool, &reg).await.unwrap(), 1);
    assert_eq!(extra.apply_columns(&*pool, &reg).await.unwrap(), 0);

    // Create the plain join table for `Book.tags`.
    let join_entity = reg
        .model("Book")
        .unwrap()
        .associations
        .get("tags")
        .unwrap()
        .join
        .as_ref()
        .unwrap()
        .entity
        .clone()
        .expect("join entity attached");
    let stmt = pool
        .backend()
        .build_schema(&join_entity.0.create_table(pool.backend()));
    pool.execute(stmt).await.expect("create join table");

    // Verify metadata: comments, ignore_fields, deprecation, description, methods.
    let book_meta = reg.model("Book").unwrap();
    assert_eq!(
        book_meta.definition.comment.as_deref(),
        Some("A catalog book")
    );
    assert!(book_meta
        .definition
        .ignore_fields
        .contains(&"internalCode".to_string()));
    assert_eq!(
        book_meta.field_deprecation("ratingAvg").as_deref(),
        Some("Use ratingScore instead")
    );
    assert!(book_meta
        .definition
        .expose
        .class_methods
        .query
        .contains_key("featuredCount"));
    assert!(book_meta
        .definition
        .expose
        .class_methods
        .mutations
        .contains_key("rebuildIndex"));
    assert!(book_meta
        .definition
        .expose
        .instance_methods
        .query
        .contains_key("summary"));
    assert!(book_meta
        .definition
        .expose
        .instance_methods
        .mutations
        .contains_key("archive"));
    assert!(book_meta
        .definition
        .expose
        .instance_methods
        .mutations
        .contains_key("stampRating"));

    let user_meta = reg.model("User").unwrap();
    assert_eq!(
        user_meta.definition.comment.as_deref(),
        Some("Application user")
    );
    assert_eq!(
        user_meta
            .field("isBookingTarget")
            .unwrap()
            .description
            .as_deref(),
        Some("Whether this user accepts bookings")
    );

    // Create a user omitting `isBookingTarget` (gets default false) and `bio` (null).
    let w = writer(&reg, &pool);
    let ann_rows = w
        .mutate(
            "User",
            &create_one(json!({ "userName": "ann", "disabled": false })),
        )
        .await
        .expect("create ann");
    assert_eq!(ann_rows.len(), 1);
    assert_eq!(ann_rows[0]["isBookingTarget"], json!(false));
    assert_eq!(ann_rows[0]["bio"], Value::Null);

    // Create a user setting columns from BOTH extensions; beforeValidate hook trims `bio`.
    let bob_rows = w
        .mutate(
            "User",
            &create_one(json!({
                "userName": "bob",
                "disabled": false,
                "isBookingTarget": true,
                "bio": "  hello world  "
            })),
        )
        .await
        .expect("create bob");
    assert_eq!(bob_rows.len(), 1);
    assert_eq!(bob_rows[0]["isBookingTarget"], json!(true));
    assert_eq!(bob_rows[0]["bio"], json!("hello world"));
    let bob_id = bob_rows[0]["id"].clone();

    // Create a Booking and Profile for Bob, then read via extended `has_many` / `has_one` / `belongs_to`.
    w.mutate(
        "Booking",
        &create_one(json!({ "title": "Intro", "userId": bob_id })),
    )
    .await
    .expect("create booking");
    w.mutate(
        "Profile",
        &create_one(json!({ "headline": "Builder", "userId": bob_id })),
    )
    .await
    .expect("create profile");

    let reader = Reader::new(&reg, pool.backend());
    let users = reader
        .list(
            &*pool,
            "User",
            &ListQuery {
                order: vec![("id".into(), false)],
                ..Default::default()
            },
        )
        .await
        .expect("read users");
    assert_eq!(users.len(), 2);
    assert_eq!(users[0]["userName"], json!("ann"));
    assert_eq!(users[0]["isBookingTarget"], json!(false));
    assert_eq!(users[1]["userName"], json!("bob"));

    let bob_bookings = related(&reader, &pool, "User", "bookings", &users[1]).await;
    assert_eq!(bob_bookings.len(), 1);
    assert_eq!(bob_bookings[0]["title"], json!("Intro"));

    let bob_profiles = related(&reader, &pool, "User", "profile", &users[1]).await;
    assert_eq!(bob_profiles.len(), 1);
    assert_eq!(bob_profiles[0]["headline"], json!("Builder"));

    let booking_owner = related(&reader, &pool, "Booking", "user", &bob_bookings[0]).await;
    assert_eq!(booking_owner.len(), 1);
    assert_eq!(booking_owner[0]["userName"], json!("bob"));

    // Also test eager JOIN read over extended columns & extended relationships.
    let eager = reader
        .list_eager(
            &*pool,
            "User",
            &ListQuery {
                order: vec![("id".into(), false)],
                ..Default::default()
            },
            &[
                "id".into(),
                "userName".into(),
                "isBookingTarget".into(),
                "bio".into(),
            ],
            &[EagerInclude {
                rel: "bookings".into(),
                ..Default::default()
            }],
        )
        .await
        .expect("eager list");
    assert_eq!(eager.len(), 2);
    let bob_eager_booking = eager[1]
        .rows
        .iter()
        .find(|(path, _)| path == "bookings")
        .and_then(|(_, r)| r.as_ref())
        .expect("bob eager booking");
    assert_eq!(bob_eager_booking["title"], json!("Intro"));

    // Create a Book using the extended `stampRating` transform + update + `belongs_to_many`.
    let mut apply_map = Map::new();
    apply_map.insert("stampRating".into(), json!({ "value": 5 }));
    let book_rows = w
        .mutate(
            "Book",
            &MutationArgs {
                create: vec![json!({
                    "title": "Dune",
                    "subtitle": "Messiah",
                    "tags": { "create": [{ "label": "sci-fi" }] }
                })],
                apply: Some(apply_map),
                ..Default::default()
            },
        )
        .await
        .expect("create book");
    assert_eq!(book_rows[0]["ratingAvg"], json!(5));
    assert_eq!(book_rows[0]["subtitle"], json!("Messiah"));
    let book_id = book_rows[0]["id"].clone();

    // Update extended column.
    w.mutate(
        "Book",
        &MutationArgs {
            update: vec![json!({
                "where": { "id": { "eq": book_id } },
                "input": { "ratingAvg": 4 }
            })],
            ..Default::default()
        },
    )
    .await
    .expect("update book");

    let books = reader
        .list(&*pool, "Book", &ListQuery::default())
        .await
        .expect("read books");
    assert_eq!(books[0]["ratingAvg"], json!(4));
    let book_tags = related(&reader, &pool, "Book", "tags", &books[0]).await;
    assert_eq!(book_tags.len(), 1);
    assert_eq!(book_tags[0]["label"], json!("sci-fi"));

    // Invoke extended class and instance methods directly.
    let reg_arc = Arc::new(reg);
    let make_call = |method: &str, row: Option<Map<String, Value>>| MethodCall {
        model: "Book".into(),
        method: method.into(),
        args: Map::new(),
        context: Value::Null,
        row,
        conn: pool.clone(),
        registry: reg_arc.clone(),
    };
    let book_m = reg_arc.model("Book").unwrap();
    assert_eq!(
        (book_m.methods.class["featuredCount"])(make_call("featuredCount", None))
            .await
            .unwrap(),
        json!(42)
    );
    assert_eq!(
        (book_m.methods.class["rebuildIndex"])(make_call("rebuildIndex", None))
            .await
            .unwrap(),
        json!(true)
    );
    assert_eq!(
        (book_m.methods.instance["summary"])(make_call("summary", Some(books[0].clone())))
            .await
            .unwrap(),
        json!("Book: Dune")
    );
    assert_eq!(
        (book_m.methods.instance["archive"])(make_call("archive", Some(books[0].clone())))
            .await
            .unwrap(),
        json!(true)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pass_2_relationships_can_reference_pass_1_columns() {
    let base_reg = registry_from_json(base_definitions());
    let _tmp = common::TempDb::new("extend-pass2");
    let pool = common::sqlite_pool(&_tmp.0).await;
    common::create_tables(&base_reg, &pool).await;

    let ext = ModelExtensions::new()
        .extend("Book", |m| {
            m.column(ColumnExt::new("owner_id", DataType::new("INTEGER")))
                .belongs_to("owner", "User", "ownerId")
                .writable("ownerId")
        })
        .extend("User", |m| m.has_many("ownedBooks", "Book", "ownerId"));

    let mut reg = base_reg;
    reg.apply_extensions(&ext).expect("apply pass1+pass2");
    assert_eq!(ext.apply_columns(&*pool, &reg).await.unwrap(), 1);

    // Check FK metadata was marked in pass 2.
    let owner_field = reg.model("Book").unwrap().field("ownerId").unwrap();
    assert!(owner_field.foreign_key);
    assert_eq!(owner_field.foreign_target.as_deref(), Some("User"));
    assert_eq!(owner_field.writable, Some(true));

    let w = writer(&reg, &pool);
    let u = w
        .mutate(
            "User",
            &create_one(json!({ "userName": "alice", "disabled": false })),
        )
        .await
        .unwrap();
    let uid = u[0]["id"].clone();
    w.mutate(
        "Book",
        &create_one(json!({ "title": "Rust", "ownerId": uid })),
    )
    .await
    .unwrap();

    let reader = Reader::new(&reg, pool.backend());
    let users = reader
        .list(&*pool, "User", &ListQuery::default())
        .await
        .unwrap();
    let owned = related(&reader, &pool, "User", "ownedBooks", &users[0]).await;
    assert_eq!(owned.len(), 1);
    assert_eq!(owned[0]["title"], json!("Rust"));

    let books = reader
        .list(&*pool, "Book", &ListQuery::default())
        .await
        .unwrap();
    let owner = related(&reader, &pool, "Book", "owner", &books[0]).await;
    assert_eq!(owner.len(), 1);
    assert_eq!(owner[0]["userName"], json!("alice"));
}

#[test]
fn alter_statements_generate_portable_sql_and_check_geometry() {
    let mut reg = registry_from_json(base_definitions());
    let ext = ModelExtensions::new()
        .extend("User", |m| {
            m.column(
                ColumnExt::new("is_booking_target", DataType::new("BOOLEAN"))
                    .not_null()
                    .default(json!(false)),
            )
            .column(ColumnExt::new("bio", DataType::new("TEXT")))
            .column(ColumnExt::new("handle", DataType::new("STRING")).unique())
        })
        .extend("Book", |m| {
            m.column(ColumnExt::new("rating_avg", DataType::new("INTEGER")))
        });
    reg.apply_extensions(&ext).unwrap();

    let pg = ext.alter_statements(&reg, Backend::Postgres).unwrap();
    assert_eq!(pg.len(), 4);
    assert!(pg[0].contains("ALTER TABLE \"books\" ADD COLUMN \"rating_avg\""));
    assert!(pg[1].contains("ALTER TABLE \"users\" ADD COLUMN \"is_booking_target\""));
    assert!(pg[1].contains("NOT NULL"));
    assert!(pg[1].contains("DEFAULT FALSE"));
    assert!(pg[2].contains("ALTER TABLE \"users\" ADD COLUMN \"bio\""));
    assert!(pg[3].contains("UNIQUE"));

    let sqlite = ext.alter_statements(&reg, Backend::Sqlite).unwrap();
    assert_eq!(sqlite.len(), 4);
    assert!(sqlite[1].contains("ALTER TABLE \"users\" ADD COLUMN \"is_booking_target\""));
    assert!(sqlite[1].contains("NOT NULL"));

    let mysql = ext.alter_statements(&reg, Backend::MySql).unwrap();
    assert_eq!(mysql.len(), 4);
    assert!(mysql[1].contains("ALTER TABLE `users` ADD COLUMN `is_booking_target`"));
    assert!(mysql[1].contains("NOT NULL"));

    // PostGIS geometry extension column: allowed on Postgres, refused on SQLite/MySQL.
    let mut geo_reg = registry_from_json(base_definitions());
    let geo_ext = ModelExtensions::new().extend("Book", |m| {
        m.column(ColumnExt::new(
            "location",
            Geometry::point(3857).data_type(),
        ))
    });
    geo_reg.apply_extensions(&geo_ext).unwrap();

    let pg_geo = geo_ext
        .alter_statements(&geo_reg, Backend::Postgres)
        .unwrap();
    assert_eq!(pg_geo.len(), 1);
    assert!(pg_geo[0].contains("geometry(Point,3857)"), "{}", pg_geo[0]);

    for b in [Backend::Sqlite, Backend::MySql] {
        let err = geo_ext
            .alter_statements(&geo_reg, b)
            .unwrap_err()
            .to_string();
        assert!(err.contains("PostGIS geometry column"), "{err}");
    }

    let book_entity = geo_reg.model("Book").unwrap().entity.as_ref().unwrap();
    assert!(book_entity.0.try_create_table(Backend::Postgres).is_ok());
    assert!(book_entity.0.try_create_table(Backend::Sqlite).is_err());
    assert!(geo_reg.check_backend(Backend::Postgres).is_ok());
    assert!(geo_reg.check_backend(Backend::Sqlite).is_err());
}

#[test]
fn extension_validation_rejects_bad_definitions() {
    // Unknown model
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("DoesNotExist", |m| {
            m.column(ColumnExt::new("foo", DataType::new("STRING")))
        })
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown model"), "{err}");

    // Invalid column names
    for bad in ["", "bad-col", "BadCol", "1col", &"a".repeat(64)] {
        let mut reg = registry_from_json(base_definitions());
        let err = ModelExtensions::new()
            .extend("User", |m| {
                m.column(ColumnExt::new(bad, DataType::new("STRING")))
            })
            .apply(&mut reg)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not a plain SQL column name"),
            "input `{bad}`: {err}"
        );
    }

    // Valid boundary identifiers succeed
    let mut reg = registry_from_json(base_definitions());
    ModelExtensions::new()
        .extend("User", |m| {
            m.column(ColumnExt::new("_valid_1", DataType::new("STRING")))
                .column(ColumnExt::new("a".repeat(63), DataType::new("STRING")))
        })
        .apply(&mut reg)
        .expect("boundary identifiers valid");

    // Duplicate field across two extensions
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("User", |m| {
            m.column(ColumnExt::new("nickname", DataType::new("STRING")))
        })
        .extend("User", |m| {
            m.column(ColumnExt::new("nickname", DataType::new("STRING")))
        })
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already exists"), "{err}");

    // Duplicate field colliding with base model field
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("User", |m| {
            m.column(
                ColumnExt::new("alt_user_name", DataType::new("STRING")).field_name("userName"),
            )
        })
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("field `userName` already exists"), "{err}");

    // Duplicate SQL column with different field_name
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("User", |m| {
            m.column(ColumnExt::new("user_name", DataType::new("STRING")).field_name("login"))
        })
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("column `user_name` already exists"), "{err}");

    // Duplicate relationship
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("User", |m| m.has_many("bookings", "Booking", "userId"))
        .extend("User", |m| m.has_many("bookings", "Booking", "userId"))
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("relationship `bookings` already exists"),
        "{err}"
    );

    // Unknown target model
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("User", |m| m.has_many("ghosts", "Ghost", "userId"))
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown target model"), "{err}");

    // Unknown FK on target (has_many)
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("User", |m| m.has_many("bookings", "Booking", "noSuchFk"))
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("has no field `noSuchFk`"), "{err}");

    // Unknown FK on source (belongs_to)
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("Booking", |m| m.belongs_to("user", "User", "missingFk"))
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("has no field `missingFk`"), "{err}");

    // Unknown field in writable / readonly
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("User", |m| m.readonly("ghostField"))
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("unknown field `ghostField`"), "{err}");

    // Duplicate method
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("Book", |m| {
            m.class_method(
                "dup",
                ExposedMethod::returns(MethodType::gql("Int!")),
                |_| async { Ok(json!(1)) },
            )
            .class_mutation(
                "dup",
                ExposedMethod::returns(MethodType::gql("Int!")),
                |_| async { Ok(json!(2)) },
            )
        })
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("method `dup` already exists"), "{err}");

    // Invalid default value type
    let mut reg = registry_from_json(base_definitions());
    let err = ModelExtensions::new()
        .extend("User", |m| {
            m.column(ColumnExt::new("age", DataType::new("INTEGER")).default(json!("not-an-int")))
        })
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid default value"), "{err}");

    // Invalid geometry spec
    let mut reg = registry_from_json(base_definitions());
    let bad_geo: DataType = serde_json::from_value(json!(["GEOMETRY", "CIRCLE"])).unwrap();
    let err = ModelExtensions::new()
        .extend("Book", |m| m.column(ColumnExt::new("pos", bad_geo)))
        .apply(&mut reg)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not a PostGIS geometry kind"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn belongs_to_many_through_model_and_pascal_case_table_apply_columns() {
    // Models without explicit tableName get PascalCase plural tables ("Members", "Teams", "Memberships").
    let defs = json!([
        {
            "name": "Member",
            "options": { "timestamps": false },
            "define": { "name": { "type": "STRING", "allowNull": false } }
        },
        {
            "name": "Team",
            "options": { "timestamps": false },
            "define": { "name": { "type": "STRING", "allowNull": false } }
        },
        {
            "name": "Membership",
            "options": { "timestamps": false },
            "define": {
                "memberId": { "type": "INTEGER", "allowNull": false },
                "teamId": { "type": "INTEGER", "allowNull": false }
            }
        }
    ]);
    let base_reg = registry_from_json(defs);
    let _tmp = common::TempDb::new("extend-btm-pascal");
    let pool = common::sqlite_pool(&_tmp.0).await;
    common::create_tables(&base_reg, &pool).await;

    let mut ext = ModelExtensions::new().extend("Member", |m| {
        m.column(ColumnExt::new("nickname", DataType::new("STRING")))
            .belongs_to_many("teams", "Team", "Membership", "memberId", "teamId")
    });
    let more = ModelExtensions::new().extend("Membership", |m| {
        m.column(ColumnExt::new("role", DataType::new("STRING")).default(json!("member")))
            .writable("memberId")
            .writable("teamId")
    });
    ext.merge(more);

    let mut reg = base_reg;
    reg.apply_extensions(&ext).expect("apply btm through model");

    // Verify through_model flags and FK marking.
    let assoc = &reg.model("Member").unwrap().associations["teams"];
    assert!(assoc.through_model);
    let membership = reg.model("Membership").unwrap();
    assert!(membership.field("memberId").unwrap().foreign_key);
    assert_eq!(
        membership
            .field("memberId")
            .unwrap()
            .foreign_target
            .as_deref(),
        Some("Member")
    );
    assert!(membership.field("teamId").unwrap().foreign_key);
    assert_eq!(
        membership
            .field("teamId")
            .unwrap()
            .foreign_target
            .as_deref(),
        Some("Team")
    );

    // apply_columns works cleanly on PascalCase tables ("Members", "Memberships").
    assert_eq!(ext.apply_columns(&*pool, &reg).await.unwrap(), 2);
    assert_eq!(ext.apply_columns(&*pool, &reg).await.unwrap(), 0);

    let w = writer(&reg, &pool);
    let m = w
        .mutate(
            "Member",
            &create_one(json!({ "name": "Ada", "nickname": "ada" })),
        )
        .await
        .unwrap();
    let t = w
        .mutate("Team", &create_one(json!({ "name": "Core" })))
        .await
        .unwrap();
    w.mutate(
        "Membership",
        &create_one(json!({ "memberId": m[0]["id"], "teamId": t[0]["id"], "role": "lead" })),
    )
    .await
    .unwrap();

    let reader = Reader::new(&reg, pool.backend());
    let teams = related(&reader, &pool, "Member", "teams", &m[0]).await;
    assert_eq!(teams.len(), 1);
    assert_eq!(teams[0]["name"], json!("Core"));
}

#[cfg(feature = "diesel")]
#[tokio::test(flavor = "multi_thread")]
async fn diesel_adapter_supports_extensions_and_apply_columns() {
    let base_reg = registry_from_json(base_definitions());
    let _tmp = common::TempDb::new("extend-diesel");
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncSqliteConnection>(
        &_tmp.0.display().to_string(),
    )
    .await
    .expect("diesel connect");

    common::create_tables(&base_reg, &pool).await;

    let ext = ModelExtensions::new().extend("User", |m| {
        m.column(
            ColumnExt::new("is_booking_target", DataType::new("BOOLEAN"))
                .not_null()
                .default(json!(false)),
        )
        .column(ColumnExt::new("bio", DataType::new("TEXT")))
        .has_many("bookings", "Booking", "userId")
    });

    let mut reg = base_reg;
    reg.apply_extensions(&ext).unwrap();

    assert_eq!(ext.apply_columns(&*pool, &reg).await.unwrap(), 2);
    assert_eq!(ext.apply_columns(&*pool, &reg).await.unwrap(), 0);

    let w = writer(&reg, &pool);
    let created = w
        .mutate(
            "User",
            &create_one(json!({
                "userName": "diesel_user",
                "disabled": false,
                "bio": "from diesel"
            })),
        )
        .await
        .expect("diesel insert");
    assert_eq!(created[0]["isBookingTarget"], json!(false));
    assert_eq!(created[0]["bio"], json!("from diesel"));

    let rows = Reader::new(&reg, pool.backend())
        .list(
            &*pool,
            "User",
            &ListQuery {
                order: vec![("id".into(), false)],
                ..Default::default()
            },
        )
        .await
        .expect("list");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["userName"], json!("diesel_user"));
    assert_eq!(rows[0]["bio"], json!("from diesel"));
}

#[cfg(feature = "sea-orm")]
mod seaorm_models {
    use super::*;
    use ormize::{describe, Models};
    use sea_orm::{ActiveModelTrait, Set};

    mod user {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "users")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub user_name: String,
            pub disabled: bool,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    mod booking {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "bookings")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub title: String,
            pub user_id: i32,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {
            #[sea_orm(
                belongs_to = "super::user::Entity",
                from = "Column::UserId",
                to = "super::user::Column::Id"
            )]
            User,
        }

        impl Related<super::user::Entity> for Entity {
            fn to() -> RelationDef {
                Relation::User.def()
            }
        }

        impl ActiveModelBehavior for ActiveModel {}
    }

    mod book {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "books")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub title: String,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn models_extend_runs_before_writable_fks_and_global_hooks() {
        let models = Models::new()
            .model(describe::<user::Entity>("User"))
            .model(
                describe::<booking::Entity>("Booking").belongs_to("user", booking::Relation::User),
            )
            .model(describe::<book::Entity>("Book"))
            // Multiple `.extend("User", ...)` calls merge in order.
            .extend("User", |m| {
                m.column(
                    ColumnExt::new("is_booking_target", DataType::new("BOOLEAN"))
                        .not_null()
                        .default(json!(false)),
                )
                .has_many("bookings", "Booking", "userId")
            })
            .extend("User", |m| {
                m.column(ColumnExt::new("bio", DataType::new("TEXT")))
                    .hook("beforeValidate", |v| {
                        if let Some(bio) = v.get("bio").and_then(Value::as_str) {
                            v["bio"] = Value::String(bio.trim().to_string());
                        }
                        Ok(())
                    })
            })
            // Extended FK columns: `ownerId` becomes writable via `writable_foreign_keys(true)`,
            // while `reviewerId` explicitly opts out with `.readonly("reviewerId")`.
            .extend("Book", |m| {
                m.column(ColumnExt::new("owner_id", DataType::new("INTEGER")))
                    .column(ColumnExt::new("reviewer_id", DataType::new("INTEGER")))
                    .belongs_to("owner", "User", "ownerId")
                    .belongs_to("reviewer", "User", "reviewerId")
                    .readonly("reviewerId")
            })
            .writable_foreign_keys(true)
            .global_hook("beforeValidate", |model, v| {
                if model == "User" {
                    if let Some(bio) = v.get("bio").and_then(Value::as_str) {
                        v["bio"] = Value::String(format!("{bio}!"));
                    }
                }
                Ok(())
            });

        let reg = models.registry().expect("registry with extensions");

        // Verify writable_foreign_keys ran AFTER extensions.
        let book = reg.model("Book").unwrap();
        assert!(book.field("ownerId").unwrap().foreign_key);
        assert_eq!(book.field("ownerId").unwrap().writable, Some(true));
        assert!(book.field("reviewerId").unwrap().foreign_key);
        assert_eq!(book.field("reviewerId").unwrap().writable, Some(false));

        // Verify `ExtendedEntity::register_schema` keeps the base SeaORM entity registration.
        let _tmp = common::TempDb::new("extend-seaorm");
        let sea_db = sea_orm::Database::connect(format!("sqlite://{}?mode=rwc", _tmp.0.display()))
            .await
            .expect("seaorm connect");
        let mut sb = sea_db.get_schema_builder();
        for m in reg.models.values() {
            sb = m.entity.as_ref().unwrap().0.register_schema(sb);
        }
        sb.apply(&sea_db).await.expect("apply base seaorm schema");

        // Apply missing extension columns via ormize's adapter-agnostic helper.
        let pool = ormize::adapter::sea_orm::pool(sea_db.clone());
        assert_eq!(
            models
                .extensions()
                .apply_columns(&*pool, &reg)
                .await
                .unwrap(),
            4
        );
        assert_eq!(
            models
                .extensions()
                .apply_columns(&*pool, &reg)
                .await
                .unwrap(),
            0
        );

        // Base SeaORM ActiveModel still inserts cleanly while extended columns use defaults/NULL.
        user::ActiveModel {
            user_name: Set("ann".into()),
            disabled: Set(false),
            ..Default::default()
        }
        .insert(&sea_db)
        .await
        .expect("base seaorm insert");

        // Writer create exercises BOTH extended hook (trim) AND global_hook (append `!`) in order.
        let w = writer(&reg, &pool);
        let bob = w
            .mutate(
                "User",
                &create_one(json!({
                    "userName": "bob",
                    "disabled": false,
                    "isBookingTarget": true,
                    "bio": "  hello  "
                })),
            )
            .await
            .expect("create bob");
        assert_eq!(bob[0]["bio"], json!("hello!"));
        assert_eq!(bob[0]["isBookingTarget"], json!(true));
        let bob_id = bob[0]["id"].clone();

        w.mutate(
            "Booking",
            &create_one(json!({ "title": "Session", "userId": bob_id })),
        )
        .await
        .expect("create booking");

        w.mutate(
            "Book",
            &create_one(json!({ "title": "Guide", "ownerId": bob_id })),
        )
        .await
        .expect("create book");

        let reader = Reader::new(&reg, pool.backend());
        let users = reader
            .list(
                &*pool,
                "User",
                &ListQuery {
                    order: vec![("id".into(), false)],
                    ..Default::default()
                },
            )
            .await
            .expect("list users");
        assert_eq!(users.len(), 2);
        assert_eq!(users[0]["userName"], json!("ann"));
        assert_eq!(users[0]["isBookingTarget"], json!(false));
        assert_eq!(users[0]["bio"], Value::Null);
        assert_eq!(users[1]["userName"], json!("bob"));
        assert_eq!(users[1]["bio"], json!("hello!"));
        let bob_bookings = related(&reader, &pool, "User", "bookings", &users[1]).await;
        assert_eq!(bob_bookings.len(), 1);
        assert_eq!(bob_bookings[0]["title"], json!("Session"));

        let books = reader
            .list(&*pool, "Book", &ListQuery::default())
            .await
            .expect("list books");
        let owner = related(&reader, &pool, "Book", "owner", &books[0]).await;
        assert_eq!(owner.len(), 1);
        assert_eq!(owner[0]["userName"], json!("bob"));
    }
}
