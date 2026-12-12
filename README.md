# ormize-rs

A Rust port of [gqlize](https://github.com/Azerothian/gqlize)'s ormize: the
GraphQL-free model layer, over a pluggable database adapter:
[SeaORM](https://www.sea-ql.org/SeaORM/) or [Diesel](https://diesel.rs/).

- **Adapters.** Every statement is built with sea-query and run by an
  adapter (`ormize::adapter::Connection`): `adapter::sea_orm::pool(conn)`
  (feature `sea-orm`, default) or `adapter::diesel::connect::<C>(url).await`
  (feature `diesel`, a `diesel-async` + `deadpool` pool running Postgres and
  MySQL natively async on Tokio, and SQLite via `SyncConnectionWrapper`).
  Transactions nest as savepoints on both.
- **Transaction pooling.** Works behind PgBouncer / Supavisor in
  transaction mode; an opt-in mode for poolers without prepared statement
  support (see [Postgres poolers](#postgres-poolers-pgbouncer-supavisor)).
- **Read replicas.** `adapter::replicas::ReadReplicas::new(primary,
  replicas)` sends each `SELECT` outside a transaction to the next replica
  (round robin) and everything else, transactions included, to the primary,
  as Sequelize's `replication` option; over connections of either adapter.
- **Models.** Rust-first SeaORM entities described as gqlize models
  (`describe::<Entity>("Name")`, `Models` builder; SeaORM adapter only),
  Diesel tables (`adapter::diesel::model::<table>("Name")`, a `Definition`),
  or gqlize `Definition`s kept as data. Models without a SeaORM entity run
  from their metadata (`table::TableEntity`) on any adapter. Associations (`belongsTo`, `hasOne`, `hasMany`,
  `belongsToMany`), soft delete, hooks (model and global), methods.
- **Transactional write hooks.** Async `before_write` / `after_write`
  hooks (`ormize::hook`, per model or for every model) run on the write's
  own transaction, so audit, revision, numbering and search rows commit or
  roll back with the record.
- **Multi-column soft delete.** `options.softDelete` names more columns
  (`deletedBy` from the request context, a shared `deletionId`, ...) that
  a delete sets with `deletedAt` and a restore clears with it.
- **Optimistic locking.** `options.version` (Sequelize's `version`):
  every update, delete and restore compares and swaps the row's version
  and raises it; a stale write fails with `code() == Some(STALE)`.
- **Schemas.** `options.schema` (or a SeaORM entity's `schema_name`, or a
  Diesel `schema.table`) puts a model's table in a Postgres schema; every
  statement ormize builds, RLS DDL included, names it `schema.table`.
- **Side tables.** `options.sides` (or `ModelExtension::side_table`) adds
  flattened 1:1 extension tables, often in other schemas: their fields are
  the model's as `<side>.<field>`, LEFT JOINed on reads and inserted /
  upserted / stamped / deleted with the record in its transaction. Which
  sides a request includes is `Permission::side` (narrowed by
  `ListQuery::sides`); naming an excluded side's field is refused with
  `SIDE_NOT_INCLUDED`.
- **Reads and writes.** Portable `where` trees, ordering, paging (offset,
  or keyset with an `after` cursor on the sort plus the key), counts,
  includes, and gqlize's relationship verbs on create / update / delete, all
  on either adapter. SQLite, Postgres and MySQL.
- **Permissions and scopes.** Role-based permissions and row scopes, checked
  in Rust; opt-in refusal (`FORBIDDEN_FIELD`) of filters and sorts naming a
  denied field; **Postgres row-level security** policies, their DDL
  (`rls::generate_rls_sql`) and per-transaction settings.
- **CSV.** csv-parse-compatible reading (from an upload value, bytes or any
  `io::Read`), header paths, uploads in one transaction, multi-file imports
  with `@ref` tokens. Opt-in: NULL as an empty cell instead of `\N`, a
  formula guard on export (OWASP CSV injection), `\n` line ends on export,
  reading files that mix `\r\n`, `\n` and `\r` line ends (as Excel writes
  them), relaxed quotes (a stray `"` in an unquoted cell is data), caps on
  columns and cell length; read and limit errors carry their counts (row,
  line, field counts, limit) for callers to word.
- **Read cache.** Pluggable store (`MemoryCacheStore` LRU), TTL, request
  merging, per-model invalidation tags.
- **Dates.** Dates and times are [`time`](https://docs.rs/time) values
  (`ormize::dates`). The opt-in feature `chrono` also accepts chrono values
  and SeaORM entities with chrono fields; without it (the default) nothing in
  ormize depends on chrono.

## Postgres poolers (PgBouncer, Supavisor)

ormize keeps no session state: RLS settings are `set_config(…, true)` and
the role `SET LOCAL ROLE`, per transaction; locks are
`pg_advisory_xact_lock`; no `SET`, `LISTEN` / `NOTIFY`, temporary tables or
`lastval()`. Session-mode pooling needs nothing. In **transaction mode**
(PgBouncer `pool_mode = transaction`, Supavisor transaction mode) the drivers'
prepared statements are what can break (`prepared statement "sqlx_s_1" does
not exist` / `already exists`):

- **PgBouncer 1.21 or later with `max_prepared_statements > 0`** (or a
  Supavisor release that supports named prepared statements in transaction
  mode; check yours): nothing to set. Only that PgBouncer setup is tested
  here. Use the adapters as for
  a direct connection. With SeaORM, PgBouncer refuses sqlx's
  `extra_float_digits` startup parameter unless it is listed in
  `ignore_startup_parameters`; or drop it with
  `ConnectOptions::map_sqlx_postgres_opts(|o| o.extra_float_digits(None))`.
- **Otherwise** (older PgBouncer, `max_prepared_statements = 0`): connect
  with `adapter::sea_orm::connect_for_transaction_pooling(opts)` or
  `adapter::diesel::connect_for_transaction_pooling::<AsyncPgConnection>(url)`
  (Diesel on Postgres needs the feature `diesel-postgres-pooling`, which
  opens each connection with its own `tokio-postgres` client inside a
  transaction, since diesel-async prepares its set-up statements; without
  it the call does not compile).
  They turn the driver's statement cache off and wrap the pool in
  `adapter::transaction_pooling`, which runs each statement issued outside a
  transaction in a transaction of its own (a `BEGIN` and a `COMMIT` more), so
  parse, bind and execute reach one server connection. Turning the cache off
  alone is not enough: sqlx then parses and binds the unnamed statement in
  separate round trips, which can reach different server connections. To
  build the pieces yourself: `adapter::sea_orm::transaction_pooling_options`
  (or `transaction_pooling_pg_options` to compose with your own
  `map_sqlx_postgres_opts`), `adapter::diesel::manager_config_for_transaction_pooling`,
  then `adapter::transaction_pooling(pool)`. Wrap each pool, replicas
  included, before handing them to `ReadReplicas`.
- Behind a transaction-mode pooler, avoid SeaORM's
  `ConnectOptions::set_schema_search_path` (a session `SET`; ormize names
  `schema.table` itself) and `ConnectOptions::statement_timeout` (a startup
  `options` parameter PgBouncer refuses; set it on the role or database).
- Run migrations and startup DDL (`rls::generate_rls_sql`, table creation)
  over a direct or session-mode connection where you can.

`tests/transaction_pooling.rs` runs both adapters through PgBouncers set up
each way (`ORMIZE_PGBOUNCER`, `ORMIZE_PGBOUNCER_PREPARED`); see its header.

[gqlize-rs](https://github.com/Azerothian/gqlize-rs) builds the GraphQL
schema on top of it; [parton-rs](https://github.com/Azerothian/parton-rs)
serves that as a sandwich slice.

## Conformance

The RLS SQL is checked byte for byte against the real gqlize: fixtures in
`tests/rls/fixtures` run through gqlize (`tests/rls/regen.sh`, pinned commit)
to make `tests/rls/golden`. Query behaviour is covered by gqlize-rs's
conformance suite.

## Commands

```sh
cargo test                       # SeaORM, SQLite
cargo test --features diesel     # both adapters, and that they agree
cargo test --no-default-features --features diesel,sqlite   # Diesel alone
# both adapters against real servers (two empty databases each):
ORMIZE_PG_A=postgres://.../a ORMIZE_PG_B=postgres://.../b \
ORMIZE_MYSQL_A=mysql://.../a ORMIZE_MYSQL_B=mysql://.../b \
  cargo test --all-features --test adapters
# through PgBouncer in transaction mode: prepared statements off / on
ORMIZE_PGBOUNCER=postgres://.../a ORMIZE_PGBOUNCER_PREPARED=postgres://.../a \
  cargo test --all-features --test transaction_pooling
cargo clippy --all-targets --all-features -- -D warnings
GQLIZE_SRC=/path/to/gqlize tests/rls/regen.sh tests/rls/fixtures/<name>.json
```
