//! A mutation plugin takes over the writes of the models it claims; a
//! request marked `direct` (the plugin's executor) writes them.

#![cfg(all(feature = "sqlite", any(feature = "sea-orm", feature = "diesel")))]

use std::sync::{Arc, Mutex};

use ormize::adapter::BoxFut;
use ormize::csv::{CsvOperation, RowArgs};
use ormize::plugin::{CsvCall, MutationCall, MutationPlugin};
use ormize::read::{ListQuery, Reader, Row};
use ormize::scope::ScopeCx;
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, OrmError, Registry};
use serde_json::{json, Value};

/// Records the calls it takes and answers with a made-up row.
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<MutationCall>>,
    csv: Mutex<Vec<CsvCall>>,
}

impl MutationPlugin for Recorder {
    fn claims(&self, model: &str) -> bool {
        model == "Note"
    }

    fn mutate(&self, call: MutationCall) -> BoxFut<'static, Result<Vec<Row>, OrmError>> {
        self.calls.lock().unwrap().push(call);
        Box::pin(async {
            Ok(vec![json!({"id": 99, "text": "elsewhere"})
                .as_object()
                .cloned()
                .unwrap()])
        })
    }

    fn csv(&self, call: CsvCall) -> BoxFut<'static, Result<Vec<Row>, OrmError>> {
        self.csv.lock().unwrap().push(call);
        Box::pin(async { Ok(vec![]) })
    }
}

/// A plugin that only claims: CSV uploads to its models are refused.
struct ClaimOnly;

impl MutationPlugin for ClaimOnly {
    fn claims(&self, model: &str) -> bool {
        model == "Note"
    }
    fn mutate(&self, _: MutationCall) -> BoxFut<'static, Result<Vec<Row>, OrmError>> {
        Box::pin(async { Ok(vec![]) })
    }
}

mod common;

/// A database file with the registry's tables, through whichever adapter is
/// compiled in.
async fn setup(registry: &Registry) -> (common::TempDb, ormize::adapter::Pool) {
    let db = common::TempDb::new("plugin");
    let pool = common::sqlite_pool(&db.0).await;
    common::create_tables(registry, &pool).await;
    (db, pool)
}

#[tokio::test(flavor = "multi_thread")]
async fn claimed_models_go_to_the_plugin_unless_direct() {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        { "name": "Note", "define": { "text": { "type": "STRING" } } },
        { "name": "Tag", "define": { "label": { "type": "STRING" } } }
    ]))
    .unwrap();
    let recorder = Arc::new(Recorder::default());
    let mut registry = Registry::new(defs).unwrap();
    registry.plugins.mutation = Some(recorder.clone());
    let (_db, pool) = setup(&registry).await;
    let backend = pool.backend();
    let create = |text: &str| MutationArgs {
        create: vec![json!({ "text": text })],
        ..Default::default()
    };
    let count = |model: &'static str| {
        let registry = &registry;
        let pool = &pool;
        async move {
            Reader::new(registry, backend)
                .count(&**pool, model, &ListQuery::default())
                .await
                .unwrap()
        }
    };

    // a claimed model: handed off, nothing written here
    let scope = ScopeCx::new(None, json!({"user": {"id": 7}}));
    let writer = Writer {
        registry: &registry,
        backend,
        conn: &*pool,
        keys: &RawKeys,
        scope: Some(&scope),
        args: Value::Null,
    };
    let rows = writer.mutate("Note", &create("a")).await.unwrap();
    assert_eq!(rows[0]["text"], "elsewhere");
    assert_eq!(count("Note").await, 0);
    let calls = recorder.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model, "Note");
    assert_eq!(calls[0].context, json!({"user": {"id": 7}}));
    // the arguments survive the trip as JSON
    let shipped: MutationArgs =
        serde_json::from_value(serde_json::to_value(&calls[0].args).unwrap()).unwrap();
    assert_eq!(shipped, create("a"));

    // an unclaimed model is written here
    writer
        .mutate(
            "Tag",
            &MutationArgs {
                create: vec![json!({"label": "x"})],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(count("Tag").await, 1);

    // the executor (direct) writes the claimed model itself
    let mut direct = ScopeCx::new(None, json!({}));
    direct.direct = true;
    let writer = Writer {
        registry: &registry,
        backend,
        conn: &*pool,
        keys: &RawKeys,
        scope: Some(&direct),
        args: Value::Null,
    };
    writer.mutate("Note", &create("b")).await.unwrap();
    assert_eq!(count("Note").await, 1);
    assert_eq!(recorder.calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn csv_uploads_to_claimed_models_go_to_the_plugin_or_are_refused() {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        { "name": "Note", "define": { "text": { "type": "STRING" } } }
    ]))
    .unwrap();
    let rows = vec![(
        1,
        RowArgs {
            input: Some(json!({"text": "a"})),
            where_: None,
        },
    )];
    let recorder = Arc::new(Recorder::default());
    let mut registry = Registry::new(defs.clone()).unwrap();
    registry.plugins.mutation = Some(recorder.clone());
    let (_db, pool) = setup(&registry).await;
    let scope = ScopeCx::new(None, json!({"user": {"id": 3}}));
    let writer = Writer {
        registry: &registry,
        backend: pool.backend(),
        conn: &*pool,
        keys: &RawKeys,
        scope: Some(&scope),
        args: Value::Null,
    };
    let apply = json!({"stamp": true}).as_object().cloned();
    writer
        .write_csv("Note", CsvOperation::Create, &rows, apply.as_ref())
        .await
        .unwrap();
    let calls = recorder.csv.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].rows, rows);
    // the upload's transforms travel with it, for the executor's write_csv
    assert_eq!(calls[0].apply, apply);
    assert_eq!(calls[0].context, json!({"user": {"id": 3}}));

    // a plugin that does not run CSV refuses it: nothing bypasses it
    let mut registry = Registry::new(defs).unwrap();
    registry.plugins.mutation = Some(Arc::new(ClaimOnly));
    let (_db2, pool) = setup(&registry).await;
    let writer = Writer {
        registry: &registry,
        backend: pool.backend(),
        conn: &*pool,
        keys: &RawKeys,
        scope: Some(&scope),
        args: Value::Null,
    };
    assert!(writer
        .write_csv("Note", CsvOperation::Create, &rows, None)
        .await
        .is_err());
    let n = Reader::new(&registry, pool.backend())
        .count(&*pool, "Note", &ListQuery::default())
        .await
        .unwrap();
    assert_eq!(n, 0);
}
