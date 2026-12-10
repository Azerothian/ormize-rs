//! Date and time columns of every flavour (`timestamp`, `timestamptz`,
//! `date`, `time`), plus `uuid` / `numeric` / `jsonb`: written on create and
//! update, read back, and filtered with every comparison operator.
//!
//! The SeaORM entity takes each `time` type SeaORM maps a column to
//! (`OffsetDateTime`, `PrimitiveDateTime`, `Date`, `Time`) and, with the
//! `chrono` feature, a second one each chrono type (`DateTimeWithTimeZone`,
//! `DateTimeUtc`, `DateTime`, `Date`, `Time`): a value of the wrong flavour
//! made SeaORM's `ActiveModel::set` panic. The
//! writes run on SQLite always; on Postgres with `ORMIZE_PG_A` (and the
//! Diesel adapter with `ORMIZE_PG_B`), where the filters run too: a filter
//! value bound as text failed there (`operator does not exist: timestamp
//! with time zone < text`). The Postgres sessions run in a non-UTC time
//! zone, so a value read in the session's zone would show.

#![cfg(feature = "sea-orm")]

#[cfg(feature = "postgres")]
use ormize::adapter::Backend;
use ormize::adapter::Pool;
use ormize::read::{ListQuery, Reader};
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry};
use serde_json::{json, Value};

mod common;

mod booking {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "bookings")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub label: String,
        pub starts_at: TimeDateTimeWithTimeZone,
        pub ends_at: Option<TimeDateTimeWithTimeZone>,
        pub noted_at: Option<TimeDateTime>,
        pub day: Option<TimeDate>,
        pub at: Option<TimeTime>,
        pub ref_id: Option<Uuid>,
        pub amount: Option<Decimal>,
        #[sea_orm(column_type = "JsonBinary")]
        pub meta: Option<Json>,
        pub created_at: TimeDateTimeWithTimeZone,
        pub updated_at: TimeDateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The same entity in chrono types.
#[cfg(feature = "chrono")]
mod chrono_booking {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "bookings")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub label: String,
        pub starts_at: DateTimeWithTimeZone,
        pub ends_at: Option<DateTimeUtc>,
        pub noted_at: Option<DateTime>,
        pub day: Option<Date>,
        pub at: Option<Time>,
        pub ref_id: Option<Uuid>,
        pub amount: Option<Decimal>,
        #[sea_orm(column_type = "JsonBinary")]
        pub meta: Option<Json>,
        pub created_at: DateTimeWithTimeZone,
        pub updated_at: DateTimeWithTimeZone,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// `Booking` from the entity; `Slot` from a definition (no entity: the
/// generic table, `timestamp` / `date` / `time` / `uuid` columns).
struct Regs {
    booking: Registry,
    slot: Registry,
}

impl Regs {
    fn of(&self, model: &str) -> &Registry {
        if model == "Booking" {
            &self.booking
        } else {
            &self.slot
        }
    }
}

fn registry() -> Regs {
    regs(
        ormize::Models::new()
            .model(ormize::describe::<booking::Entity>("Booking"))
            .registry()
            .expect("registry"),
    )
}

/// `Booking` from the chrono entity.
#[cfg(feature = "chrono")]
fn chrono_registry() -> Regs {
    regs(
        ormize::Models::new()
            .model(ormize::describe::<chrono_booking::Entity>("Booking"))
            .registry()
            .expect("registry"),
    )
}

fn regs(booking: Registry) -> Regs {
    let defs: Vec<Definition> = serde_json::from_value(json!([{
        "name": "Slot",
        "define": {
            "label": { "type": "STRING", "allowNull": false },
            "startsAt": { "type": "DATE", "field": "starts_at" },
            "day": { "type": "DATEONLY" },
            "at": { "type": "TIME" },
            "refId": { "type": "UUID", "field": "ref_id" }
        }
    }]))
    .expect("definitions");
    Regs {
        booking,
        slot: Registry::new(defs).expect("registry"),
    }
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

async fn labels(regs: &Regs, pool: &Pool, model: &str, where_: Value) -> Vec<String> {
    let rows = Reader::new(regs.of(model), pool.backend())
        .list(
            &**pool,
            model,
            &ListQuery {
                where_: Some(where_.clone()),
                order: vec![("id".into(), false)],
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{model} where {where_}: {}", e.message));
    rows.iter()
        .map(|r| r["label"].as_str().unwrap_or_default().to_string())
        .collect()
}

const A: &str = "7f1c2b9e-3a4d-4e5f-8a6b-1c2d3e4f5a6b";
const B: &str = "00000000-0000-0000-0000-000000000001";

/// Create, update and read back both models; returns the rows read.
async fn writes(regs: &Regs, pool: &Pool) -> Vec<Value> {
    common::create_tables(&regs.booking, pool).await;
    common::create_tables(&regs.slot, pool).await;
    let w = writer(&regs.booking, pool);
    let created = w
        .mutate(
            "Booking",
            &MutationArgs {
                create: vec![
                    json!({
                        "label": "a",
                        // the same instant in three spellings
                        "startsAt": "2024-03-01T10:00:00+10:00",
                        "endsAt": "2024-03-01T02:00:00Z",
                        "notedAt": "2024-03-01 01:00:00",
                        "day": "2024-03-01",
                        "at": "09:30:00",
                        "refId": A,
                        "amount": "12.50",
                        "meta": { "k": 1, "tags": ["x"] }
                    }),
                    json!({
                        "label": "b",
                        "startsAt": "2024-03-02T00:00:00.000Z",
                        "endsAt": "2024-03-02T02:00:00Z",
                        "notedAt": "2024-03-02T01:00:00.000Z",
                        "day": "2024-03-02",
                        "at": "18:45:10",
                        "refId": B,
                        "amount": "3",
                        "meta": { "k": 2 }
                    }),
                    json!({ "label": "c", "startsAt": "2024-03-03T00:00:00Z" }),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("create bookings");
    assert_eq!(created.len(), 3);
    assert_eq!(created[0]["startsAt"], json!("2024-03-01T00:00:00.000Z"));
    assert_eq!(created[0]["endsAt"], json!("2024-03-01T02:00:00.000Z"));
    assert_eq!(created[0]["notedAt"], json!("2024-03-01T01:00:00.000Z"));
    assert_eq!(created[0]["day"], json!("2024-03-01"));
    assert_eq!(created[0]["at"], json!("09:30:00"));
    assert_eq!(created[0]["refId"], json!(A));
    assert!(created[0]["createdAt"].is_string(), "{:?}", created[0]);
    assert_eq!(created[2]["endsAt"], Value::Null);

    w.mutate(
        "Booking",
        &MutationArgs {
            update: vec![json!({
                "where": { "label": { "eq": "c" } },
                "input": {
                    "startsAt": "2024-03-03T12:00:00+02:00",
                    "endsAt": "2024-03-03T11:00:00Z",
                    "notedAt": "2024-03-03T09:00:00Z",
                    "day": "2024-03-03",
                    "at": "07:00",
                    "refId": "11111111-2222-4333-8444-555555555555",
                    "amount": "0.10",
                    "meta": [1, 2]
                }
            })],
            ..Default::default()
        },
    )
    .await
    .expect("update booking");

    writer(&regs.slot, pool).mutate(
        "Slot",
        &MutationArgs {
            create: vec![
                json!({ "label": "a", "startsAt": "2024-03-01T10:00:00+10:00", "day": "2024-03-01", "at": "09:30:00", "refId": A }),
                json!({ "label": "b", "startsAt": "2024-03-02T00:00:00Z", "day": "2024-03-02", "at": "18:45:10", "refId": B }),
                json!({ "label": "c" }),
            ],
            update: vec![json!({
                "where": { "label": { "eq": "c" } },
                "input": { "startsAt": "2024-03-03T10:00:00Z", "day": "2024-03-03", "at": "07:00:00" }
            })],
            ..Default::default()
        },
    )
    .await
    .expect("create and update slots");

    let mut seen = Vec::new();
    for model in ["Booking", "Slot"] {
        let rows = Reader::new(regs.of(model), pool.backend())
            .list(
                &**pool,
                model,
                &ListQuery {
                    order: vec![("id".into(), false)],
                    ..Default::default()
                },
            )
            .await
            .expect("list");
        seen.push(Value::Array(
            rows.into_iter()
                .map(|mut r| {
                    r.remove("createdAt");
                    r.remove("updatedAt");
                    Value::Object(r)
                })
                .collect(),
        ));
    }
    let c = &seen[0][2];
    assert_eq!(c["startsAt"], json!("2024-03-03T10:00:00.000Z"));
    assert_eq!(c["endsAt"], json!("2024-03-03T11:00:00.000Z"));
    assert_eq!(c["notedAt"], json!("2024-03-03T09:00:00.000Z"));
    assert_eq!(c["day"], json!("2024-03-03"));
    assert_eq!(c["at"], json!("07:00:00"));
    assert_eq!(seen[1][0]["startsAt"], json!("2024-03-01T00:00:00.000Z"));
    assert_eq!(seen[1][2]["at"], json!("07:00:00"));
    seen
}

/// Every comparison on every date/time column, in both models, with values
/// in other offsets than the stored ones; then uuid, numeric and jsonb.
#[cfg(feature = "postgres")]
async fn filters(regs: &Regs, pool: &Pool) {
    let check = |model: &'static str, where_: Value, want: &'static [&'static str]| {
        let where_ = where_.clone();
        async move {
            assert_eq!(
                labels(regs, pool, model, where_.clone()).await,
                want.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                "{model} where {where_}"
            );
        }
    };
    // startsAt: a 00:00Z, b 2024-03-02 00:00Z, c 2024-03-03 10:00Z
    for model in ["Booking", "Slot"] {
        let f = "startsAt";
        check(
            model,
            json!({ f: { "eq": "2024-03-01T10:00:00+10:00" } }),
            &["a"],
        )
        .await;
        check(
            model,
            json!({ f: { "eq": "2024-03-01T00:00:00.000Z" } }),
            &["a"],
        )
        .await;
        check(
            model,
            json!({ f: { "ne": "2024-03-01T00:00:00Z" } }),
            &["b", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "is": "2024-03-02T00:00:00Z" } }),
            &["b"],
        )
        .await;
        check(
            model,
            json!({ f: { "not": "2024-03-02T00:00:00Z" } }),
            &["a", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "gt": "2024-03-01T00:00:00Z" } }),
            &["b", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "gte": "2024-03-02T10:00:00+10:00" } }),
            &["b", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "lt": "2024-03-02T00:00:00.000Z" } }),
            &["a"],
        )
        .await;
        check(
            model,
            json!({ f: { "lte": "2024-03-02 00:00:00" } }),
            &["a", "b"],
        )
        .await;
        check(
            model,
            json!({ f: { "between": ["2024-03-01T12:00:00Z", "2024-03-03T10:00:00Z"] } }),
            &["b", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "notBetween": ["2024-03-01T12:00:00Z", "2024-03-03T09:00:00Z"] } }),
            &["a", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "in": ["2024-03-01T00:00:00Z", "2024-03-03T20:00:00+10:00"] } }),
            &["a", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "notIn": ["2024-03-01T00:00:00Z"] } }),
            &["b", "c"],
        )
        .await;
        check(model, json!({ f: { "lt": "2024-03-02" } }), &["a"]).await;

        // day: a 03-01, b 03-02, c 03-03
        let f = "day";
        check(model, json!({ f: { "eq": "2024-03-02" } }), &["b"]).await;
        check(model, json!({ f: { "ne": "2024-03-02" } }), &["a", "c"]).await;
        check(model, json!({ f: { "gt": "2024-03-01" } }), &["b", "c"]).await;
        check(model, json!({ f: { "gte": "2024-03-02" } }), &["b", "c"]).await;
        check(model, json!({ f: { "lt": "2024-03-02" } }), &["a"]).await;
        check(model, json!({ f: { "lte": "2024-03-02" } }), &["a", "b"]).await;
        check(
            model,
            json!({ f: { "between": ["2024-03-02", "2024-03-03"] } }),
            &["b", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "notBetween": ["2024-03-02", "2024-03-03"] } }),
            &["a"],
        )
        .await;
        check(
            model,
            json!({ f: { "in": ["2024-03-01", "2024-03-03"] } }),
            &["a", "c"],
        )
        .await;
        check(
            model,
            json!({ f: { "notIn": ["2024-03-01"] } }),
            &["b", "c"],
        )
        .await;

        // at: a 09:30:00, b 18:45:10, c 07:00:00
        let f = "at";
        check(model, json!({ f: { "eq": "09:30:00" } }), &["a"]).await;
        check(model, json!({ f: { "eq": "09:30" } }), &["a"]).await;
        check(model, json!({ f: { "ne": "09:30:00" } }), &["b", "c"]).await;
        check(model, json!({ f: { "gt": "09:30:00" } }), &["b"]).await;
        check(model, json!({ f: { "gte": "09:30:00" } }), &["a", "b"]).await;
        check(model, json!({ f: { "lt": "09:30:00" } }), &["c"]).await;
        check(model, json!({ f: { "lte": "09:30:00" } }), &["a", "c"]).await;
        check(
            model,
            json!({ f: { "between": ["08:00", "19:00"] } }),
            &["a", "b"],
        )
        .await;
        check(
            model,
            json!({ f: { "notBetween": ["08:00", "19:00"] } }),
            &["c"],
        )
        .await;
        check(
            model,
            json!({ f: { "in": ["07:00:00", "18:45:10"] } }),
            &["b", "c"],
        )
        .await;
        check(model, json!({ f: { "notIn": ["07:00:00"] } }), &["a", "b"]).await;

        // uuid
        let f = "refId";
        check(model, json!({ f: { "eq": A } }), &["a"]).await;
        check(model, json!({ f: { "eq": A.to_uppercase() } }), &["a"]).await;
        // a Slot's `c` has no uuid: `<>` / `NOT IN` never match NULL
        let others: &'static [&'static str] = if model == "Booking" {
            &["b", "c"]
        } else {
            &["b"]
        };
        check(model, json!({ f: { "ne": A } }), others).await;
        check(model, json!({ f: { "in": [A, B] } }), &["a", "b"]).await;
        check(model, json!({ f: { "notIn": [A] } }), others).await;
    }

    // timestamptz as DateTimeUtc, and a naive timestamp
    check(
        "Booking",
        json!({ "endsAt": { "gte": "2024-03-02T12:00:00+10:00" } }),
        &["b", "c"],
    )
    .await;
    check(
        "Booking",
        json!({ "endsAt": { "lt": "2024-03-02T02:00:00Z" } }),
        &["a"],
    )
    .await;
    check(
        "Booking",
        json!({ "endsAt": { "between": ["2024-03-01T02:00:00Z", "2024-03-02T02:00:00Z"] } }),
        &["a", "b"],
    )
    .await;
    check(
        "Booking",
        json!({ "notedAt": { "eq": "2024-03-01T11:00:00+10:00" } }),
        &["a"],
    )
    .await;
    check(
        "Booking",
        json!({ "notedAt": { "gt": "2024-03-01T01:00:00Z" } }),
        &["b", "c"],
    )
    .await;
    check(
        "Booking",
        json!({ "notedAt": { "in": ["2024-03-02T01:00:00Z", "2024-03-03 09:00:00"] } }),
        &["b", "c"],
    )
    .await;
    // numeric
    check("Booking", json!({ "amount": { "gte": "3" } }), &["a", "b"]).await;
    check(
        "Booking",
        json!({ "amount": { "in": ["12.5", "0.1"] } }),
        &["a", "c"],
    )
    .await;
    check(
        "Booking",
        json!({ "amount": { "between": ["1", "20"] } }),
        &["a", "b"],
    )
    .await;
    // jsonb
    check(
        "Booking",
        json!({ "meta": { "contains": { "k": 1 } } }),
        &["a"],
    )
    .await;
    check("Booking", json!({ "meta": { "eq": { "k": 2 } } }), &["b"]).await;
    check("Booking", json!({ "meta": { "eq": null } }), &[]).await;

    // a value that is not a date: the database's error, not a panic
    let err = Reader::new(&regs.booking, pool.backend())
        .list(
            &**pool,
            "Booking",
            &ListQuery {
                where_: Some(json!({ "startsAt": { "lt": "soon" } })),
                ..Default::default()
            },
        )
        .await
        .expect_err("not a date");
    assert!(!err.message.is_empty());
}

/// Date comparisons on SQLite, which compares the stored text: a filter's
/// value is bound in the spelling the column was written in, whichever
/// path (an entity's or ormize's statements) wrote it.
#[cfg(feature = "sqlite")]
async fn sqlite_filters(regs: &Regs, pool: &Pool) {
    for model in ["Booking", "Slot"] {
        for (where_, want) in [
            (
                json!({ "startsAt": { "lt": "2024-03-02T00:00:00.000Z" } }),
                vec!["a"],
            ),
            (
                json!({ "startsAt": { "lte": "2024-03-02T10:00:00+10:00" } }),
                vec!["a", "b"],
            ),
            (
                json!({ "startsAt": { "eq": "2024-03-01T10:00:00+10:00" } }),
                vec!["a"],
            ),
            (
                json!({ "startsAt": { "in": ["2024-03-01T00:00:00Z", "2024-03-03T10:00:00Z"] } }),
                vec!["a", "c"],
            ),
            (json!({ "day": { "gte": "2024-03-02" } }), vec!["b", "c"]),
            (json!({ "at": { "eq": "09:30:00" } }), vec!["a"]),
            (json!({ "at": { "lt": "09:30" } }), vec!["c"]),
        ] {
            assert_eq!(
                labels(regs, pool, model, where_.clone()).await,
                want,
                "{model} where {where_}"
            );
        }
    }
    let n = Reader::new(&regs.booking, pool.backend())
        .count(
            &**pool,
            "Booking",
            &ListQuery {
                where_: Some(json!({ "notedAt": { "gte": "2024-03-02T01:00:00Z" } })),
                ..Default::default()
            },
        )
        .await
        .expect("count");
    assert_eq!(n, 2);
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread")]
async fn every_date_flavour_is_written_on_sqlite() {
    let db = common::TempDb::new("temporal");
    let pool = common::sqlite_pool(&db.0).await;
    let regs = registry();
    writes(&regs, &pool).await;
    sqlite_filters(&regs, &pool).await;
    // equality on the stored spelling still works
    assert_eq!(
        labels(
            &regs,
            &pool,
            "Booking",
            json!({ "day": { "eq": "2024-03-02" } })
        )
        .await,
        vec!["b"]
    );
    // SQLite stores dates as the text it stored when they were chrono values
    // (sqlx's spelling), so older databases filter and sort the same
    use ormize::adapter::{ColumnSpec, Stmt};
    use sea_query::ColumnType as T;
    let cols = [
        ColumnSpec::new("s", T::Text),
        ColumnSpec::new("d", T::Text),
        ColumnSpec::new("t", T::Text),
    ];
    let rows = pool
        .query(
            Stmt::raw(
                "SELECT CAST(starts_at AS TEXT) AS s, CAST(day AS TEXT) AS d, \
                 CAST(at AS TEXT) AS t FROM \"Slots\" ORDER BY id",
            ),
            &cols,
        )
        .await
        .expect("raw");
    let text = |v: &sea_query::Value| match v {
        sea_query::Value::String(s) => s.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        rows[0].iter().map(text).collect::<Vec<_>>(),
        [
            Some("2024-03-01 00:00:00".to_string()),
            Some("2024-03-01".to_string()),
            Some("09:30:00".to_string())
        ]
    );
    let slot = Reader::new(&regs.slot, pool.backend())
        .list(
            &*pool,
            "Slot",
            &ListQuery {
                where_: Some(json!({ "startsAt": { "lt": "2024-03-02T00:00:00Z" } })),
                ..Default::default()
            },
        )
        .await
        .expect("filter");
    assert_eq!(slot.len(), 1);

    // the chrono entity
    #[cfg(feature = "chrono")]
    {
        let db = common::TempDb::new("temporal-chrono");
        let pool = common::sqlite_pool(&db.0).await;
        let regs = chrono_registry();
        writes(&regs, &pool).await;
        sqlite_filters(&regs, &pool).await;
    }
}

/// The Postgres URL with its sessions in a non-UTC zone.
#[cfg(feature = "postgres")]
fn brisbane(url: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{url}{sep}options=-c%20TimeZone%3DAustralia%2FBrisbane")
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn every_date_flavour_is_written_and_filtered_on_postgres() {
    let Ok(a) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool = ormize::adapter::sea_orm::pool(
        sea_orm::Database::connect(brisbane(&a))
            .await
            .expect("connect"),
    );
    assert_eq!(pool.backend(), Backend::Postgres);
    for t in ["bookings", "Slots"] {
        pool.execute(ormize::adapter::Stmt::raw(format!(
            "DROP TABLE IF EXISTS \"{t}\""
        )))
        .await
        .expect("drop");
    }
    let regs = registry();
    let sea = writes(&regs, &pool).await;
    filters(&regs, &pool).await;
    // the chrono entity, on the same columns
    #[cfg(feature = "chrono")]
    {
        for t in ["bookings", "Slots"] {
            pool.execute(ormize::adapter::Stmt::raw(format!(
                "DROP TABLE IF EXISTS \"{t}\""
            )))
            .await
            .expect("drop");
        }
        let regs = chrono_registry();
        assert_eq!(writes(&regs, &pool).await, sea);
        filters(&regs, &pool).await;
    }

    // the Diesel adapter: the definition model (an entity needs SeaORM)
    #[cfg(feature = "diesel")]
    if let Ok(b) = std::env::var("ORMIZE_PG_B") {
        let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(
            &brisbane(&b),
        )
        .await
        .expect("connect");
        let slots = registry();
        pool.execute(ormize::adapter::Stmt::raw("DROP TABLE IF EXISTS \"Slots\""))
            .await
            .expect("drop");
        common::create_tables(&slots.slot, &pool).await;
        let _ = sea;
        let w = writer(&slots.slot, &pool);
        w.mutate(
            "Slot",
            &MutationArgs {
                create: vec![
                    json!({ "label": "a", "startsAt": "2024-03-01T10:00:00+10:00", "day": "2024-03-01", "at": "09:30:00", "refId": A }),
                    json!({ "label": "b", "startsAt": "2024-03-02T00:00:00Z", "day": "2024-03-02", "at": "18:45:10", "refId": B }),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("diesel create");
        for (where_, want) in [
            (
                json!({ "startsAt": { "lt": "2024-03-02T00:00:00Z" } }),
                vec!["a"],
            ),
            (
                json!({ "startsAt": { "between": ["2024-03-01T05:00:00+10:00", "2024-03-01T00:00:00Z"] } }),
                vec!["a"],
            ),
            (json!({ "day": { "gte": "2024-03-02" } }), vec!["b"]),
            (json!({ "at": { "in": ["09:30"] } }), vec!["a"]),
            (json!({ "refId": { "eq": B } }), vec!["b"]),
        ] {
            assert_eq!(
                labels(&slots, &pool, "Slot", where_.clone()).await,
                want,
                "diesel: {where_}"
            );
        }
    }
}
