//! Read replicas over two SQLite files that do not replicate: what a read
//! returns shows which database answered it. Reads outside a transaction go
//! to the replica; writes, and everything inside a transaction, go to the
//! primary.

#![cfg(all(feature = "sqlite", any(feature = "sea-orm", feature = "diesel")))]

mod common;

use ormize::adapter::replicas::ReadReplicas;
use ormize::adapter::Pool;
use ormize::read::{ListQuery, Reader};
use ormize::write::{MutationArgs, RawKeys, Writer};
use ormize::{Definition, Registry};
use serde_json::{json, Value};

fn registry() -> Registry {
    let defs: Vec<Definition> = serde_json::from_value(json!([
        { "name": "Note", "define": { "text": { "type": "STRING" } } }
    ]))
    .unwrap();
    Registry::new(defs).unwrap()
}

async fn texts(registry: &Registry, db: &dyn ormize::adapter::Connection) -> Vec<Value> {
    Reader::new(registry, db.backend())
        .list(db, "Note", &ListQuery::default())
        .await
        .unwrap()
        .into_iter()
        .map(|r| r["text"].clone())
        .collect()
}

async fn create(registry: &Registry, conn: &dyn ormize::adapter::Connection, text: &str) {
    Writer {
        registry,
        backend: conn.backend(),
        conn,
        keys: &RawKeys,
        scope: None,
        args: Value::Null,
    }
    .mutate(
        "Note",
        &MutationArgs {
            create: vec![json!({ "text": text })],
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

async fn verify_replicas(primary: Pool, replica: Pool) {
    let registry = registry();
    common::create_tables(&registry, &primary).await;
    common::create_tables(&registry, &replica).await;
    // a row only the replica has
    create(&registry, &*replica, "on the replica").await;

    let rr = ReadReplicas::new(primary.clone(), vec![replica.clone()]);
    let pool: Pool = rr.clone();

    // a write through the replicated pool lands on the primary only
    create(&registry, &*pool, "written").await;
    assert_eq!(texts(&registry, &*primary).await, vec![json!("written")]);
    assert_eq!(
        texts(&registry, &*replica).await,
        vec![json!("on the replica")]
    );

    // a read outside a transaction is answered by the replica
    let (reads, writes) = (rr.reads(), rr.writes());
    assert_eq!(
        texts(&registry, &*pool).await,
        vec![json!("on the replica")]
    );
    assert_eq!(rr.reads(), reads + 1);
    assert_eq!(rr.writes(), writes);

    // inside a transaction, reads see the primary (and the transaction's
    // own writes)
    let txn = pool.begin().await.unwrap();
    assert!(txn.in_transaction());
    assert_eq!(
        texts(&registry, txn.connection()).await,
        vec![json!("written")]
    );
    create(&registry, txn.connection(), "in the transaction").await;
    assert_eq!(
        texts(&registry, txn.connection()).await,
        vec![json!("written"), json!("in the transaction")]
    );
    txn.commit().await.unwrap();
    assert_eq!(
        rr.reads(),
        reads + 1,
        "nothing in the transaction hit a replica"
    );
    assert_eq!(
        texts(&registry, &*primary).await,
        vec![json!("written"), json!("in the transaction")]
    );
    assert_eq!(
        texts(&registry, &*replica).await,
        vec![json!("on the replica")]
    );

    // with no replicas, reads go to the primary
    let alone: Pool = ReadReplicas::new(primary.clone(), vec![]);
    assert_eq!(texts(&registry, &*alone).await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_go_to_the_replica_writes_and_transactions_to_the_primary() {
    let (primary_db, replica_db) = (
        common::TempDb::new("primary"),
        common::TempDb::new("replica"),
    );
    let primary = common::sqlite_pool(&primary_db.0).await;
    let replica = common::sqlite_pool(&replica_db.0).await;
    verify_replicas(primary, replica).await;
}

#[cfg(feature = "diesel")]
#[tokio::test(flavor = "multi_thread")]
async fn diesel_read_replicas() {
    let (primary_db, replica_db) = (
        common::TempDb::new("diesel-primary"),
        common::TempDb::new("diesel-replica"),
    );
    let primary =
        ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncSqliteConnection>(
            &primary_db.0.display().to_string(),
        )
        .await
        .expect("connect primary");
    let replica =
        ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncSqliteConnection>(
            &replica_db.0.display().to_string(),
        )
        .await
        .expect("connect replica");
    verify_replicas(primary, replica).await;
}
