//! Transaction pooling mode (`adapter::pooling`): the wrapper and the
//! adapters' `connect_for_transaction_pooling` on SQLite always; on
//! Postgres:
//!
//! - `ORMIZE_PGBOUNCER`: a PgBouncer in `pool_mode = transaction` with
//!   `max_prepared_statements = 0` (no prepared statement support) in front
//!   of a throwaway database. Concurrent statements, and RLS transactions of
//!   many users, through both adapters in transaction pooling mode.
//! - `ORMIZE_PGBOUNCER_PREPARED`: a PgBouncer (1.21 or later) in
//!   transaction mode with `max_prepared_statements > 0`. The same, through
//!   both adapters' plain pools (the zero-config path).
//! - `ORMIZE_PG_A` (SeaORM) / `ORMIZE_PG_B` (Diesel): the same RLS
//!   transactions on a plain pool, direct.
//!
//! The Postgres tests create the roles `ormize_tp_sea` / `ormize_tp_diesel`
//! (cluster-wide) if missing, and the tables `tp_notes_*`.

#![cfg(any(feature = "sea-orm", feature = "diesel"))]

mod common;

use ormize::adapter::{ColumnSpec, Pool, Stmt};
use sea_query::{ColumnType, Value as SqlValue};

fn text(v: &SqlValue) -> String {
    match v {
        SqlValue::String(Some(s)) => s.clone(),
        SqlValue::String(None) => String::new(),
        other => panic!("not text: {other:?}"),
    }
}

/// Plain statements, a transaction and a rollback, through `pool`.
async fn basics(pool: &Pool, table: &str) {
    pool.execute(Stmt::raw(format!("DROP TABLE IF EXISTS {table}")))
        .await
        .expect("drop");
    pool.execute(Stmt::raw(format!(
        "CREATE TABLE {table} (id INTEGER PRIMARY KEY, body TEXT NOT NULL)"
    )))
    .await
    .expect("create");
    let insert = |id: i32, body: &str| {
        let q = pool.backend().build(
            sea_query::Query::insert()
                .into_table(sea_query::Alias::new(table))
                .columns([sea_query::Alias::new("id"), sea_query::Alias::new("body")])
                .values_panic([id.into(), body.into()]),
        );
        q
    };
    pool.execute(insert(1, "a")).await.expect("insert");
    let t = pool.begin().await.expect("begin");
    t.execute(insert(2, "b")).await.expect("insert in txn");
    t.commit().await.expect("commit");
    let t = pool.begin().await.expect("begin");
    t.execute(insert(3, "c")).await.expect("insert in txn");
    t.rollback().await.expect("rollback");
    let rows = pool
        .query(
            Stmt::raw(format!("SELECT body FROM {table} ORDER BY id")),
            &[ColumnSpec::new("body", ColumnType::Text)],
        )
        .await
        .expect("select");
    let bodies: Vec<String> = rows.iter().map(|r| text(&r[0])).collect();
    assert_eq!(bodies, ["a", "b"]);
}

#[cfg(all(feature = "sea-orm", feature = "sqlite"))]
mod sea_orm_entity {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
    #[sea_orm(table_name = "tp_entity_notes")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i32,
        pub body: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

#[cfg(all(feature = "sea-orm", feature = "sqlite"))]
#[tokio::test(flavor = "multi_thread")]
async fn sea_orm_wrapped_runs_statements_and_entities() {
    let db = common::TempDb::new("tp-sea");
    let pool = ormize::adapter::transaction_pooling(common::sqlite_pool(&db.0).await);
    basics(&pool, "tp_plain").await;

    // A SeaORM entity's own queries run through the wrapper too, each in a
    // transaction of its own (`SeaRef::Own`), and commit.
    assert!(ormize::adapter::sea_orm::is_sea_orm(&*pool));
    let r = ormize::Models::new()
        .model(ormize::describe::<sea_orm_entity::Entity>("Note"))
        .registry()
        .expect("registry");
    common::create_tables(&r, &pool).await;
    let e = r.model("Note").unwrap().entity.clone().unwrap();
    let mut row = serde_json::Map::new();
    row.insert("id".into(), 1.into());
    row.insert("body".into(), "hello".into());
    e.0.insert(&*pool, row).await.expect("insert");
    let all = sea_orm::Condition::all();
    assert_eq!(e.0.count(&*pool, all.clone()).await.expect("count"), 1);
    let mut set = serde_json::Map::new();
    set.insert("body".into(), "bye".into());
    assert_eq!(
        e.0.update(&*pool, set, all.clone()).await.expect("update"),
        1
    );
    let rows = pool
        .query(
            Stmt::raw("SELECT body FROM tp_entity_notes"),
            &[ColumnSpec::new("body", ColumnType::Text)],
        )
        .await
        .expect("select");
    assert_eq!(text(&rows[0][0]), "bye");
    assert_eq!(e.0.delete(&*pool, all.clone()).await.expect("delete"), 1);
    assert_eq!(e.0.count(&*pool, all).await.expect("count"), 0);
}

#[cfg(all(feature = "diesel", feature = "sqlite"))]
#[tokio::test(flavor = "multi_thread")]
async fn diesel_connect_for_transaction_pooling() {
    use ormize::adapter::diesel::{connect_for_transaction_pooling, AsyncSqliteConnection};
    let db = common::TempDb::new("tp-diesel");
    let pool =
        connect_for_transaction_pooling::<AsyncSqliteConnection>(&db.0.display().to_string())
            .await
            .expect("connect");
    assert!(pool.as_any().is::<ormize::adapter::TransactionPooling>());
    basics(&pool, "tp_plain").await;
}

#[cfg(all(feature = "sea-orm", feature = "postgres"))]
#[test]
fn sea_orm_options_turn_the_statement_cache_off() {
    let o: sea_orm::sqlx::postgres::PgConnectOptions =
        "postgres://u:p@localhost/db".parse().expect("url");
    let o = ormize::adapter::sea_orm::transaction_pooling_pg_options(o);
    let debug = format!("{o:?}");
    assert!(debug.contains("statement_cache_capacity: 0"), "{debug}");
    assert!(debug.contains("extra_float_digits: None"), "{debug}");
    let mut opts = sea_orm::ConnectOptions::new("postgres://u:p@localhost/db");
    ormize::adapter::sea_orm::transaction_pooling_options(&mut opts);
}

/// Postgres: many statements at once outside transactions (the case that
/// breaks named and unnamed prepared statements behind a pooler without
/// prepared statement support).
#[cfg(feature = "postgres")]
async fn concurrent_statements(pool: Pool, table: &str) {
    basics(&pool, table).await;
    let mut set = tokio::task::JoinSet::new();
    for task in 0..24i32 {
        let pool = pool.clone();
        let table = table.to_string();
        set.spawn(async move {
            for i in 0..15i32 {
                let n = ColumnSpec::new("n", ColumnType::BigInteger);
                let rows = pool
                    .query(
                        Stmt::new(
                            "SELECT ($1::int + $2::int)::bigint AS n",
                            vec![task.into(), i.into()],
                        ),
                        std::slice::from_ref(&n),
                    )
                    .await
                    .expect("select sum");
                assert_eq!(rows[0][0], SqlValue::BigInt(Some((task + i) as i64)));
                let rows = pool
                    .query(
                        Stmt::new(
                            format!("SELECT count(*) AS n FROM {table} WHERE body = $1"),
                            vec![format!("t{task}").into()],
                        ),
                        std::slice::from_ref(&n),
                    )
                    .await
                    .expect("select count");
                assert_eq!(rows[0][0], SqlValue::BigInt(Some(i as i64)));
                pool.execute(Stmt::new(
                    format!("INSERT INTO {table} (id, body) VALUES ($1, $2)"),
                    vec![(1000 + task * 100 + i).into(), format!("t{task}").into()],
                ))
                .await
                .expect("insert");
                tokio::task::yield_now().await;
            }
        });
    }
    while let Some(r) = set.join_next().await {
        r.expect("task");
    }
}

/// Postgres: RLS transactions of many users at once on `pool`. Inside each,
/// the setting and role are its own and the policy shows only its rows;
/// after it, outside any transaction, no setting or role is left.
#[cfg(feature = "postgres")]
async fn rls_does_not_leak(pool: Pool, table: &str, role: &str) {
    use std::sync::Arc;

    use ormize::rls::runtime::{RlsConfig, SettingValue};
    use serde_json::json;

    let users = 6;
    let login = {
        let rows = pool
            .query(
                Stmt::raw("SELECT current_user::text AS r"),
                &[ColumnSpec::new("r", ColumnType::Text)],
            )
            .await
            .expect("login");
        text(&rows[0][0])
    };
    for sql in [
        format!(
            "DO $$ BEGIN CREATE ROLE {role} NOLOGIN; \
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
        ),
        format!("DROP TABLE IF EXISTS {table}"),
        format!("CREATE TABLE {table} (id serial PRIMARY KEY, owner text NOT NULL)"),
        format!("ALTER TABLE {table} ENABLE ROW LEVEL SECURITY"),
        format!(
            "CREATE POLICY own ON {table} \
             USING (owner = current_setting('app.user_id', true)) \
             WITH CHECK (owner = current_setting('app.user_id', true))"
        ),
        format!("GRANT SELECT, INSERT ON {table} TO {role}"),
        format!("GRANT USAGE ON SEQUENCE {table}_id_seq TO {role}"),
    ] {
        pool.execute(Stmt::raw(sql.clone()))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // A login that is not a superuser needs the role to `SET ROLE` to it.
    let _ = pool
        .execute(Stmt::raw(format!("GRANT {role} TO CURRENT_USER")))
        .await;
    for u in 0..users {
        for _ in 0..=u {
            pool.execute(Stmt::new(
                format!("INSERT INTO {table} (owner) VALUES ($1)"),
                vec![format!("u{u}").into()],
            ))
            .await
            .expect("seed");
        }
    }

    let role_name = role.to_string();
    let config = Arc::new(RlsConfig {
        role: Arc::new(move |_| Some(role_name.clone())),
        settings: Arc::new(|ctx| {
            vec![(
                "app.user_id".to_string(),
                SettingValue::from(ctx["user"].as_str().unwrap_or_default()),
            )]
        }),
        soft_delete_flag: None,
    });

    let mut set = tokio::task::JoinSet::new();
    for task in 0..24usize {
        let (pool, config) = (pool.clone(), config.clone());
        let (table, role, login) = (table.to_string(), role.to_string(), login.clone());
        set.spawn(async move {
            let who = [
                ColumnSpec::new("u", ColumnType::Text),
                ColumnSpec::new("r", ColumnType::Text),
            ];
            let who_sql = "SELECT coalesce(current_setting('app.user_id', true), '') AS u, \
                           current_user::text AS r";
            for round in 0..8usize {
                let u = (task + round) % users;
                let user = format!("u{u}");
                let txn = config
                    .begin(&*pool, &json!({ "user": user }))
                    .await
                    .expect("rls begin");
                tokio::task::yield_now().await;
                let rows = txn.query(Stmt::raw(who_sql), &who).await.expect("who");
                assert_eq!(
                    (text(&rows[0][0]), text(&rows[0][1])),
                    (user.clone(), role.clone())
                );
                let rows = txn
                    .query(
                        Stmt::raw(format!("SELECT owner FROM {table}")),
                        &[ColumnSpec::new("owner", ColumnType::Text)],
                    )
                    .await
                    .expect("rows");
                assert_eq!(rows.len(), u + 1, "{user} sees only its rows");
                assert!(rows.iter().all(|r| text(&r[0]) == user), "{user}: {rows:?}");
                // Written under the policy, then thrown away.
                txn.execute(Stmt::new(
                    format!("INSERT INTO {table} (owner) VALUES ($1)"),
                    vec![user.clone().into()],
                ))
                .await
                .expect("insert as user");
                if round % 2 == 0 {
                    txn.rollback().await.expect("rollback");
                } else {
                    // Dropped uncommitted: rolled back.
                    drop(txn);
                }
                tokio::task::yield_now().await;
                // Outside a transaction: nothing of any request left.
                let rows = pool.query(Stmt::raw(who_sql), &who).await.expect("after");
                assert_eq!(
                    (text(&rows[0][0]), text(&rows[0][1])),
                    (String::new(), login.clone()),
                    "a setting or role outlived its transaction"
                );
            }
        });
    }
    while let Some(r) = set.join_next().await {
        r.expect("task");
    }
    let rows = pool
        .query(
            Stmt::raw(format!("SELECT count(*) AS n FROM {table}")),
            &[ColumnSpec::new("n", ColumnType::BigInteger)],
        )
        .await
        .expect("count");
    let seeded = (users * (users + 1) / 2) as i64;
    assert_eq!(
        rows[0][0],
        SqlValue::BigInt(Some(seeded)),
        "nothing committed"
    );
}

#[cfg(all(feature = "sea-orm", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn through_pgbouncer_sea_orm() {
    let Ok(url) = std::env::var("ORMIZE_PGBOUNCER") else {
        eprintln!("ORMIZE_PGBOUNCER unset: skipped");
        return;
    };
    let mut opts = sea_orm::ConnectOptions::new(url);
    opts.max_connections(8);
    let pool = ormize::adapter::sea_orm::connect_for_transaction_pooling(opts)
        .await
        .expect("connect");
    concurrent_statements(pool.clone(), "tp_notes_sea_stmts").await;
    rls_does_not_leak(pool, "tp_notes_sea_rls", "ormize_tp_sea").await;
}

#[cfg(all(feature = "diesel", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn through_pgbouncer_diesel() {
    let Ok(url) = std::env::var("ORMIZE_PGBOUNCER") else {
        eprintln!("ORMIZE_PGBOUNCER unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect_for_transaction_pooling::<
        ormize::adapter::diesel::AsyncPgConnection,
    >(&url)
    .await
    .expect("connect");
    concurrent_statements(pool.clone(), "tp_notes_diesel_stmts").await;
    rls_does_not_leak(pool, "tp_notes_diesel_rls", "ormize_tp_diesel").await;
}

#[cfg(all(feature = "sea-orm", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn rls_does_not_leak_on_a_pool_sea_orm() {
    let Ok(url) = std::env::var("ORMIZE_PG_A") else {
        eprintln!("ORMIZE_PG_A unset: skipped");
        return;
    };
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(url).await.expect("connect"));
    rls_does_not_leak(pool, "tp_notes_sea_direct", "ormize_tp_sea").await;
}

#[cfg(all(feature = "diesel", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn rls_does_not_leak_on_a_pool_diesel() {
    let Ok(url) = std::env::var("ORMIZE_PG_B") else {
        eprintln!("ORMIZE_PG_B unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&url)
        .await
        .expect("connect");
    rls_does_not_leak(pool, "tp_notes_diesel_direct", "ormize_tp_diesel").await;
}

#[cfg(all(feature = "sea-orm", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn through_pgbouncer_with_prepared_statements_sea_orm() {
    let Ok(url) = std::env::var("ORMIZE_PGBOUNCER_PREPARED") else {
        eprintln!("ORMIZE_PGBOUNCER_PREPARED unset: skipped");
        return;
    };
    // PgBouncer refuses `extra_float_digits` unless told to ignore it.
    let mut opts = sea_orm::ConnectOptions::new(url);
    opts.max_connections(8)
        .map_sqlx_postgres_opts(|o| o.extra_float_digits(None));
    let pool =
        ormize::adapter::sea_orm::pool(sea_orm::Database::connect(opts).await.expect("connect"));
    concurrent_statements(pool.clone(), "tp_notes_sea_prep_stmts").await;
    rls_does_not_leak(pool, "tp_notes_sea_prep_rls", "ormize_tp_sea").await;
}

#[cfg(all(feature = "diesel", feature = "postgres"))]
#[tokio::test(flavor = "multi_thread")]
async fn through_pgbouncer_with_prepared_statements_diesel() {
    let Ok(url) = std::env::var("ORMIZE_PGBOUNCER_PREPARED") else {
        eprintln!("ORMIZE_PGBOUNCER_PREPARED unset: skipped");
        return;
    };
    let pool = ormize::adapter::diesel::connect::<ormize::adapter::diesel::AsyncPgConnection>(&url)
        .await
        .expect("connect");
    concurrent_statements(pool.clone(), "tp_notes_diesel_prep_stmts").await;
    rls_does_not_leak(pool, "tp_notes_diesel_prep_rls", "ormize_tp_diesel").await;
}
