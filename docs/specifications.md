# ormize-rs specification

This document describes how ormize-rs **behaves today**: its model, its rules
and its public API. The overview is in the [README](../README.md) and the
working rules for contributors are in [AGENTS.md](../AGENTS.md). If this
document and the code disagree, the code and its tests (`tests/`, and the
unit tests under `src/`) decide.

- **What it is:** a Rust port of the GraphQL-free model layer of
  [gqlize](https://github.com/Azerothian/gqlize) ("ormize"): model
  definitions, a resolved registry, portable filters, reads, writes and
  relationship mutations, permissions and row scopes, Postgres row-level
  security, hooks, CSV import and export, a read cache, and pluggable
  database adapters.
- **What it is not:** there is no GraphQL, HTTP or sandwich code here. Global
  ids, cursors and the schema belong to
  [gqlize-rs](https://github.com/Azerothian/gqlize-rs), which builds on this
  crate; serving belongs to parton-rs. Where this document says "the
  projection" it means such a layer.
- **Scope:** the crate as of the `mutation-plugin` branch (from commit
  `76664d3`, "Plugins: a mutation plugin and direct writes", with the fixes
  that follow it), including the `plugin` module (`MutationPlugin`,
  `ScopeCx::direct`).
- **Toolchain:** Rust 2021, `rust-version = "1.85"`. Async code is
  runtime-agnostic except where noted: the Diesel adapter and request
  batching need tokio (§3.4, §8.8).

## Contents

1. [Core concepts](#1-core-concepts)
2. [Crate layout and features](#2-crate-layout-and-features)
3. [Database adapters](#3-database-adapters)
4. [Definitions](#4-definitions)
5. [The registry](#5-the-registry)
6. [Values and column types](#6-values-and-column-types)
7. [Filters](#7-filters)
8. [Reads](#8-reads)
9. [Writes](#9-writes)
10. [Hooks and model code](#10-hooks-and-model-code)
11. [Permissions](#11-permissions)
12. [Row scopes](#12-row-scopes)
13. [Plugins](#13-plugins)
14. [The read cache](#14-the-read-cache)
15. [CSV](#15-csv)
16. [Postgres row-level security](#16-postgres-row-level-security)
17. [Errors](#17-errors)
18. [Concurrency and invariants](#18-concurrency-and-invariants)
19. [Differences from TS ormize and unsupported features](#19-differences-from-ts-ormize-and-unsupported-features)
20. [Tests and conformance](#20-tests-and-conformance)

---

## 1. Core concepts

| Term | gqlize / ormize (TS) | ormize-rs |
| --- | --- | --- |
| **Definition** | `Definition` (a model file) | `ormize::Definition` (`src/definition.rs`): the same shape, as serde data. |
| **Model** | A Sequelize model plus `getFields` / `getAssociations` | `model::Model`: a resolved model (fields, associations, primary keys, its runtime entity and its Rust method implementations). |
| **Registry** | The set of models gqlize builds from | `model::Registry`: every model in definition order, the read cache and the plugins. |
| **Entity** | The Sequelize model class | `entity::DynEntity`: type-erased find / count / insert / update / delete over one table. A SeaORM entity or a `table::TableEntity`. |
| **Adapter** | Sequelize | `adapter::Connection`: runs sea-query statements. SeaORM or Diesel. |
| **Where** | A portable `where` object | `serde_json::Value`: the same tree, compiled to a sea-query `Condition` by `filter`. |
| **Reader** | `processSelect`, includes, counts | `read::Reader`. |
| **Writer** | `processCreate` / `processUpdate` / `processDelete` / `processRestore` / `processSelect` | `write::Writer`. |
| **Permission bag** | `options.permission` | `permission::Permission` (trait); `permission::RoleBased` compiles role rules into one. |
| **Scope** | `permission.scope`, global filters, `onScopeMiss` | `scope::ScopeCx`, one per request. |
| **Plugin** | — | `plugin::MutationPlugin`: takes over the writes of models it claims (§13). |

Rows crossing the public API are JSON maps (`read::Row =
serde_json::Map<String, Value>`) keyed by **field** name. Rows inside an
entity are keyed by **column** name; `read::to_fields` and `read::to_columns`
convert between the two (§8.9).

---

## 2. Crate layout and features

### 2.1 Modules

| Module | Contents |
| --- | --- |
| `adapter` | `Connection`, `Transaction`, `Backend`, `Stmt`; `sea_orm`, `diesel`, `replicas` (§3) |
| `definition` | The gqlize `Definition` format (§4) |
| `model` | `Registry`, `Model`, `FieldMeta`, `Association`, method and hook types (§5, §10) |
| `entity` | `DynEntity`, `Find`, `EntityHandle`; SeaORM entity description (`model`, `Models`) (§5.4) |
| `table` | `TableEntity`: a model run from its metadata (§5.5) |
| `convert` | Column types and values ↔ gqlize types and JSON (§6) |
| `dates` | Parsing, printing and SQLite text of dates and times, with `time` (§6.2) |
| `geometry` | PostGIS geometry columns as GeoJSON, Postgres only (§6.1) |
| `filter` | Portable `where` → sea-query `Condition` (§7) |
| `read` | `Reader`, `ListQuery`, eager finds, batching (§8) |
| `write` | `Writer`, `MutationArgs`, `KeyTranslator` (§9) |
| `permission` | `Permission`, `Gates`, `RoleBased` (§11) |
| `scope` | `ScopeCx`, scope merging and markers (§12) |
| `plugin` | `MutationPlugin`, `Plugins` (§13) |
| `cache` | `ReadCache`, `CacheStore`, `MemoryCacheStore` (§14) |
| `csv` | Reading, writing, planning uploads and imports (§15) |
| `rls` | Policy compiler, DDL, role rules, transaction runtime (§16) |

Re-exports at the crate root: `Definition`, `DefinitionError`, `Registry`,
`OrmError`, `js_number`, and (feature `sea-orm`) `describe` (=
`entity::model`) and `Models`.

### 2.2 Cargo features

| Feature | Default | Effect |
| --- | --- | --- |
| `sea-orm` | yes | The SeaORM adapter (`adapter::sea_orm`) and SeaORM entity description (`entity::model`, `Models`). |
| `diesel` | no | The Diesel adapter (`adapter::diesel`) over `diesel-async` + `deadpool`; pulls in `tokio/rt` and `bigdecimal`. |
| `sqlite` | yes | SQLite drivers for whichever adapters are on (`sqlx-sqlite`, `diesel-async/sqlite`). |
| `postgres` | no | Postgres drivers (`sqlx-postgres` with rustls for SeaORM, `diesel-async/postgres` over `tokio-postgres`). |
| `mysql` | no | MySQL drivers (`sqlx-mysql` with rustls for SeaORM, `diesel-async/mysql` over `mysql_async`). |
| `chrono` | no | chrono values as well as `time` ones: SeaORM entities with chrono fields, and chrono `sea_query::Value`s handed in (§6.2). Turns on sea-query's and SeaORM's `with-chrono`. Off, nothing in ormize depends on chrono. |

`adapter::diesel` refuses to compile (`compile_error!`) without at least one
of `sqlite`, `postgres`, `mysql`. sea-query is always built with all three
backends, so statements can be rendered for any backend whatever drivers are
enabled. `clippy::await_holding_lock` is denied crate-wide (`Cargo.toml`
`[lints.clippy]`).

---

## 3. Database adapters

### 3.1 Contract

ormize builds every statement with sea-query and hands it, rendered for the
connection's backend, to an adapter. An adapter only executes: it binds
values, runs SQL, decodes rows to the requested types and opens
transactions.

```rust
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub enum Backend { Sqlite, Postgres, MySql }
pub struct Stmt { pub sql: String, pub values: Vec<sea_query::Value> }
pub struct ColumnSpec { pub name: String, pub ty: sea_query::ColumnType }
pub struct ExecResult { pub rows_affected: u64, pub last_insert_id: u64 }

pub trait Connection: Send + Sync + Any {
    fn backend(&self) -> Backend;
    fn query<'a>(&'a self, stmt: Stmt, columns: &'a [ColumnSpec])
        -> BoxFut<'a, Result<Vec<Vec<sea_query::Value>>, OrmError>>;
    fn execute<'a>(&'a self, stmt: Stmt) -> BoxFut<'a, Result<ExecResult, OrmError>>;
    fn begin<'a>(&'a self) -> BoxFut<'a, Result<Box<dyn Transaction>, OrmError>>;
    fn in_transaction(&self) -> bool { false }
    fn as_any(&self) -> &dyn Any;
    fn for_reads(&self) -> &dyn Connection;
    fn for_writes(&self) -> &dyn Connection;
}
pub trait Transaction: Connection {
    fn commit(&self) -> BoxFut<'_, Result<(), OrmError>>;
    fn rollback(&self) -> BoxFut<'_, Result<(), OrmError>>;
    fn connection(&self) -> &dyn Connection;
}
pub type Db<'a> = &'a dyn Connection;
pub type Pool = Arc<dyn Connection>;
```

Rules every adapter follows:

- `query` returns one `Vec` per row, one value per requested `ColumnSpec`, in
  order, typed as the spec says. `NULL` is that type's `None`
  (`convert::null_of`).
- `begin` on a pool opens a real transaction; on an open transaction it
  opens a **savepoint**. Transactions nest to any depth.
- A transaction dropped without `commit` rolls back. Statements after
  `commit` / `rollback` fail with `the transaction has already finished`.
  `rollback` after the transaction finished is a no-op.
- `in_transaction()` is `true` only on a transaction (the read cache uses
  it, §14).
- `Backend::build` renders a query statement (`$n` placeholders on Postgres,
  `?` elsewhere); `Backend::build_schema` renders DDL without values.
  `Backend::returning()` is true except on MySQL.
- `adapter::query_u64(db, stmt)` reads the first column of the first row as
  a non-negative integer (0 when absent).

### 3.2 Value coercion and error mapping

- `adapter::coerce(ty, value)` converts a loosely decoded value (what a
  dynamically typed driver returns) to the `ColumnType` asked for: integers
  from bools, floats, decimals and numeric strings; booleans from `1`, `t`,
  `true`, `TRUE`; decimals, JSON, UUIDs, date-times (via
  `convert::parse_datetime`), dates (first 10 characters), times
  (`%H:%M:%S%.f` or `%H:%M`) and bytes from text. JSON text that does not
  parse becomes a JSON string.
- `adapter::db_error(raw, db_message)` maps driver errors the way Sequelize
  words them on SQLite: a message containing `FOREIGN KEY constraint failed`
  becomes `SQLITE_CONSTRAINT: FOREIGN KEY constraint failed`; one containing
  `UNIQUE constraint failed`, `NOT NULL constraint failed`, `constraint
  failed`, `violates unique constraint` or `Duplicate entry` becomes
  `Validation error`; anything else is the database's own message when the
  driver exposes it, else the adapter's text. Both adapters route their
  errors through it.

### 3.3 SeaORM (`adapter::sea_orm`, feature `sea-orm`)

- `pool(conn: DatabaseConnection) -> Pool` wraps a connection as `SeaOrm`.
- Rows are decoded with `try_get` per spec type; a type the driver cannot
  decode directly (a `DECIMAL` on SQLite, say) is read loosely (i64, i32,
  i16, bool, Decimal, f64, f32, String, bytes, in that order) and passed
  through `coerce`.
- `ExecResult::last_insert_id` is `0` on Postgres (it uses `RETURNING`).
- `SeaOrmTxn` holds the `DatabaseTransaction` in a tokio `RwLock`; SeaORM
  rolls it back when dropped uncommitted.
- `SeaRef::of(db)` downcasts a `Db` to the SeaORM connection or transaction
  behind it, for models described from SeaORM entities (§5.4). On any other
  adapter it fails with `a model described from a SeaORM entity needs the
  SeaORM adapter`.

### 3.4 Diesel (`adapter::diesel`, feature `diesel`)

- `connect::<C: DieselConn>(url).await -> Result<Pool, OrmError>` builds a
  `diesel-async` + `deadpool` pool configured with `manager_config::<C>()` so
  `DieselConn::on_connect` runs on every new connection (SQLite turns foreign
  keys and `busy_timeout` on, as sqlx does), and verifies connectivity by
  checking out one connection. `DieselPool::new(pool)` / `pool(pool)` wraps a
  pool built elsewhere (the caller then owns `on_connect`).
- Postgres (`AsyncPgConnection`) and MySQL (`AsyncMysqlConnection`) run
  natively async on Tokio without blocking threads; SQLite
  (`AsyncSqliteConnection` = `SyncConnectionWrapper<SqliteConnection>`) runs
  through `diesel-async`'s sync wrapper.
- A `DieselTxn` keeps one pooled connection behind a `tokio::sync::Mutex`
  shared across nested savepoints (Diesel's `TransactionManager`). Dropping an
  uncommitted savepoint records a pending rollback that runs before the
  enclosing transaction's next operation; dropping an uncommitted top-level
  transaction rolls it back asynchronously before returning the connection to
  the pool (or detaches/closes the connection if rollback fails or no Tokio
  runtime is active), logging a failing rollback with `tracing::warn!`.
- `diesel::model::<T>(name) -> Definition` (`src/adapter/diesel/describe.rs`)
  describes a Diesel `table!` with a single-column primary key as a gqlize
  definition: each column becomes a field named in camelCase (`item_id` →
  `itemId`) stored in its column, typed from its Diesel SQL type, nullable
  when `Nullable<_>` (never for the key). A single integer primary key is
  auto-increment. `createdAt` + `updatedAt` turn timestamps on; with
  `deletedAt` as well the model is paranoid. The table name is rendered by
  Diesel and `freezeTableName` is set. Relationships and everything else are
  edited on the returned `Definition`.

### 3.5 Read replicas (`adapter::replicas`)

`ReadReplicas::new(primary: Pool, replicas: Vec<Pool>) -> Arc<ReadReplicas>`
is itself a `Connection`, after Sequelize's `replication` option:

- `query` with a read statement goes to the next replica, round robin
  (`AtomicUsize`); any other `query`, every `execute` and every `begin` go to
  the primary. Everything inside a transaction therefore runs on the primary.
- `is_read(sql)` is true when the statement starts (after whitespace,
  case-insensitively) with `SELECT` or `WITH` and contains none of ` FOR
  UPDATE`, ` FOR SHARE`, ` FOR NO KEY UPDATE`, ` FOR KEY SHARE`, `INSERT `,
  `UPDATE `, `DELETE `.
- With no replicas everything runs on the primary.
- `for_reads()` / `for_writes()` route SeaORM entity reads and writes the
  same way.
- `reads()` and `writes()` count statements sent to each side.
- Replication lag is not hidden: a read right after a write may not see it
  unless replication is synchronous up to apply.
- Every connection must speak the primary's backend; this is documented, not
  checked.

---

## 4. Definitions

`Definition` (`src/definition.rs`) is gqlize's model file as serde data
(`camelCase` keys), so a gqlize model translates field for field and the
conformance fixtures are read by gqlize and this crate alike.

| Field | Meaning |
| --- | --- |
| `name` | Model name (the projection's type name). |
| `define` | Columns in order (`IndexMap<String, FieldDefinition>`); order is significant. |
| `options` | `ModelOptions`: `timestamps` (default **true**), `paranoid`, `tableName`, `freezeTableName`, `schema` (§5.6), `softDelete` (§9.5), `version` (§9.9), `rls` (§16), `filters` (global filters, §12.2). |
| `relationships` | `Relationship { type, model, name, options }`; `type` is `belongsTo`, `hasOne`, `hasMany` or `belongsToMany`; options `foreignKey`, `sourceKey`, `targetKey`, `through`, `otherKey`. |
| `comment`, `comments` | Descriptions (`comments.fields` wins over a field's own). |
| `ignoreFields` | Fields left out of every generated type. |
| `deprecated`, `deprecations` | Model and member deprecations; the `deprecations` maps win, an empty reason means none. |
| `expose` | Class and instance methods (`query` / `mutations` targets), declarations only. |
| `whereOperators`, `whereOperatorTypes` | Custom operator names and their input types. |
| `override` | Per-field type / input type / description. |
| `csv` | `false` opts out; `{maxRows, maxBytes}` overrides limits. |
| `cache` | `false` opts out; `{ttl}` (ms) overrides the TTL. |

`FieldDefinition` carries `type` (a `DataType`), `field` (the column, default
the attribute name), `allowNull`, `defaultValue`, `primaryKey`,
`autoIncrement`, `unique`, `description` (wins over `comment`), `comment`,
`writable`, `deprecated`.

`DataType { name, args }` serializes as `"STRING"` or as
`["DECIMAL", 10, 2]`.

Every closure-valued part of a gqlize definition (methods, hooks,
`before` / `after`, operator implementations, override functions,
transforms) lives on `Model::methods` instead (§10); the definition keeps
only the declarations.

`Definition::validate_filters` rejects a global filter whose `where` is
missing or an empty object, and one that lists an operation other than
`read`, `update`, `delete` (see §17 for the messages).

---

## 5. The registry

### 5.1 Types

```rust
pub struct Registry {
    pub models: IndexMap<String, Model>,
    pub cache: Option<Arc<cache::ReadCache>>,
    pub plugins: plugin::Plugins,
}
pub struct Model {
    pub name: String, pub table: String, pub schema: Option<String>,
    pub definition: Definition,
    pub fields: IndexMap<String, FieldMeta>,
    pub associations: IndexMap<String, Association>,
    pub primary_key: String, pub primary_keys: Vec<String>,
    pub entity: Option<entity::EntityHandle>,
    pub methods: Methods,
}
```

`FieldMeta` holds the field name, column, data type, `primary_key`,
`allow_null` (only an explicit `allowNull: true` counts, as gqlize reads
`attr.allowNull === true`), `auto_populated` (auto-increment, a default, or
any `DATE` / `DATEONLY` type: optional on create), `default_value`,
`foreign_key`, `foreign_target`, `description`, `writable`,
`auto_increment`, `ddl_not_null` (only an explicit `allowNull: false`, or a
timestamp), `unique`, `deprecated`.

`Association` holds `name`, `kind`, `source`, `target`, `foreign_key` (on
the source for `belongsTo`, on the target for `hasOne` / `hasMany`, the
join column to the source for `belongsToMany`), `source_key`, and for
`belongsToMany` `other_key`, `target_key`, `through`, `through_model`
(the join model is registered) and `join` (a `JoinTable` when it is not;
its `schema` is the source model's).

### 5.2 `Registry::new(definitions)`: resolution rules

`Registry::new(Vec<Definition>) -> Result<Registry, DefinitionError>`
rebuilds the shape Sequelize would build:

1. Models are added in order. A repeated name fails (`model `X` is defined
   twice`); `validate_filters` runs on each.
2. **Fields.** When no field is a primary key, an `id INTEGER`
   auto-increment primary key goes **first**. Declared fields follow in
   order. With `timestamps`, `createdAt` and `updatedAt` are appended (a
   timestamp also declared as a field keeps its column); with `paranoid` as
   well, `deletedAt` is appended with `ddl_not_null = false`. `paranoid`
   without `timestamps` adds no `deletedAt`.
3. **Table name.** `tableName`, else the model name with `freezeTableName`,
   else an English plural of the name (`Item` → `Items`, `Category` →
   `Categories`, `Box` → `Boxes`).
4. **Relationships**, per model in definition order. A target that is not
   defined fails. Default key names follow Sequelize
   (`sequelize_camelize`, `singularize`):
   - `belongsTo`: foreign key `camelize(name + "_" + targetPk)` on the
     source; key `targetKey` or the target's primary key.
   - `hasOne`: foreign key on the target, `camelize(singular(name) + "_" +
     sourcePk)`; `hasMany`: `camelize(singular(source) + "_" + sourcePk)`.
     Key `sourceKey` or the source's primary key.
   - `belongsToMany` requires `through` (else an error). Foreign key
     `camelize(singular(source) + "_" + sourcePk)`; other key
     `camelize(singular(target) + "_" + targetPk)` (or `singular(name)` for
     a self-association). When `through` names a registered model the join
     keys are added to it and, if its primary key was the auto `id`, that
     `id` is dropped and the two join keys become its composite primary key
     (`primary_keys` has both). Otherwise the association gets a
     `JoinTable` with `createdAt` / `updatedAt` timestamps.
   - An added foreign key column takes the type of the key it references
     (`INTEGER` when unknown), is nullable, and is marked `foreign_key`. An
     existing field of that name is only marked.
5. `attach_tables()` gives every model without an entity, and every plain
   join table, a `TableEntity` (§5.5).

`Registry::writable_foreign_keys()` (gqlize `writableForeignKeys`) makes
every foreign key that is not also a primary key and not `writable: false`
client-writable. `Registry::new` does not call it; `Models` does when asked.

`Registry::global_keys(model)` lists primary and foreign key fields (the
projection mints global ids for them). `Association::join_columns` returns a
`belongsToMany`'s join table and its two key columns.

### 5.3 Entities

```rust
pub trait DynEntity: Send + Sync {
    fn table(&self) -> &str;
    fn find<'a>(&'a self, db: Db<'a>, q: Find) -> BoxFut<'a, Result<Vec<Map<String, Value>>, OrmError>>;
    fn count<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>>;
    fn columns(&self) -> Vec<ColumnSpec>;
    fn insert<'a>(&'a self, db: Db<'a>, values: Map<String, Value>) -> BoxFut<'a, Result<Map<String, Value>, OrmError>>;
    fn update<'a>(&'a self, db: Db<'a>, values: Map<String, Value>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>>;
    fn delete<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>>;
    #[cfg(feature = "sea-orm")] fn register_schema(&self, b: sea_orm::SchemaBuilder) -> sea_orm::SchemaBuilder;
    fn create_table(&self, backend: Backend) -> TableCreateStatement;
    // provided: create_table, refused for a table that cannot live on
    // `backend` (a geometry column anywhere but Postgres, §6.1)
    fn try_create_table(&self, backend: Backend) -> Result<TableCreateStatement, OrmError>;
}
pub struct Find { pub condition: Condition, pub order: Vec<(String, bool)>, pub limit: Option<u64>, pub offset: Option<u64> }
```

Entity rows are keyed by column. `update` with no values does nothing and
returns 0. `create_table` is for tests and quick starts.

AGENTS.md rule: nothing outside `src/adapter/` and `src/entity/seaorm.rs`
names a SeaORM or Diesel type.

### 5.4 SeaORM entities (`entity::model`, `Models`; feature `sea-orm`)

Rust-first models: `describe::<E>("Name")` returns a `ModelBuilder<E>`;
`Models::new().model(..)...registry()` derives the registry.

- Fields come from the entity's columns in declaration order, named in
  camelCase or by `rename(column, field)`. Nullability, primary keys,
  auto-increment, defaults and uniqueness come from the column definitions.
  An entity without a primary key fails.
- Relationships are declared by SeaORM relation: `belongs_to(name, rel)`
  requires a non-owner `HasOne` relation; `has_one` / `has_many` require an
  owner relation of that type; otherwise `relationship `S.r` is not a SeaORM
  ... relation`. `belongs_to_many::<J>(name, to_source, to_target)` declares
  a `belongsToMany` through junction entity `J` (through mode when `J` is
  itself a described model). Keys must be single-column. Associations end
  up in declaration order whatever their kind.
- `paranoid()` requires a `deletedAt` field (from a `deleted_at` or
  `deletedAt` column); timestamps default to on when the entity has
  `createdAt` and `updatedAt`.
- Builder methods cover the rest of a definition: `comment`,
  `field_comment`, `filter`, `class_method`, `instance_method`,
  `where_operator`, `hook`, `override_field`, `csv_off`, `csv_limits`,
  `cache_off`, `cache_ttl`, `before`, `after`, `transform`, `method_input`,
  `method_order_by`, `method_where`, deprecations, `ignore`, `writable`,
  `timestamps`, `rls`.
- `Models` options: `cache(CacheOptions)`, `mutation_plugin(Arc<dyn
  MutationPlugin>)`, `writable_foreign_keys(bool)`, `global_hook(name, f)`.
  A global hook is appended after every model's own hooks of that name and
  receives the model's name.
- At runtime these models run through the entity's own SeaORM query API
  (`find` on `db.for_reads()`, `insert` on `db.for_writes()`), so they need
  the SeaORM adapter (§3.3). An entity with a PostGIS geometry column
  (`column_type = "custom(\"geometry(Point, 3857)\")"`, §6.1) is the
  exception: SeaORM cannot read or write the column as GeoJSON, so its
  operations run as a `TableEntity` over the entity's columns (§5.5), on
  any adapter.
- A create sets each column with `ActiveModel::try_set`, never `set` (which
  panics on a value of the wrong variant). A column type does not say which
  Rust type the field is (`timestamptz` is `TimeDateTimeWithTimeZone` or,
  with the `chrono` feature, `DateTimeWithTimeZone`, `DateTimeUtc` or
  `DateTimeLocal`; `timestamp` is `TimeDateTime` or `DateTime`), so when
  `to_db_value`'s value is refused its other spellings are tried
  (`convert::flavours`: the same instant as each `time` and chrono type,
  written in UTC; a `DATEONLY` or `TIME` as chrono's; a typed `NULL` as
  every other type's `NULL`). A value none of them fit
  fails with `cannot store <v> in column `<c>`: <SeaORM's error>`. Updates
  bind the value directly (`UPDATE ... SET`), which needs no field type.

### 5.5 `TableEntity`: models from metadata

`TableEntity` (`src/table.rs`) runs a table from its column list with plain
sea-query statements on any adapter. `TableEntity::of(model)` maps each field
to a column (`convert::column_type`); `TableEntity::join(..)` describes a
model-less join table (two key columns forming the primary key, typed like
the keys they reference, plus its timestamps).

- `find` orders by `table.column`; an unknown order column fails. With an
  `OFFSET` but no `LIMIT`, SQLite and MySQL get `LIMIT i64::MAX`.
- `count` is `SELECT COUNT(*) AS n`.
- `insert` uses `RETURNING` where available. On MySQL it executes, then reads
  the row back by its key: the given key value, else `last_insert_id` for an
  auto-increment or single key; a composite key without a given value fails.
  An insert with no values is `INSERT ... DEFAULT VALUES`.
- `create_table` emits `IF NOT EXISTS`, `NOT NULL` for primary keys and
  `ddl_not_null` fields, `UNIQUE` for non-key unique fields, and a composite
  primary key index when there are several keys. A geometry column is
  emitted as its PostGIS type (`geometry(Point,3857)`, §6.1).
- A geometry column is selected as `ST_AsGeoJSON(col, 15, 2)::json` (also
  in `RETURNING`, under the column's name) and written through
  `ST_GeomFromGeoJSON`; its `ColumnSpec` from `columns()` is `Json`. A
  table with a geometry column refuses `find`, `insert` and `update` on any
  backend but Postgres.
- `schema` (set by `TableEntity::of` from the model, or `with_schema`)
  qualifies every statement: `FROM` / `INSERT INTO` / `UPDATE` / `DELETE
  FROM` / `CREATE TABLE` name `schema.table`, and `ORDER BY` columns are
  `schema.table.column`.

### 5.6 Schemas

A model's `options.schema` (Sequelize's `schema`) puts its table in a
database schema; `Model::schema` holds it. A SeaORM entity's `schema_name`
and a Diesel `table! { schema.table { .. } }` give the same. Unset, nothing
changes: tables are unqualified and found through the search path.

With a schema, every statement ormize builds names the table
`schema.table` (`Model::table_name()`): the entity's reads and writes,
`EXISTS` subqueries for required relationships, quantifier subqueries,
eager JOINs, join counts, related-row lookups, `CREATE TABLE`, extension
`ALTER TABLE` (whose catalog lookup reads that schema), and RLS DDL (§16.3).
A correlated column read from an unaliased parent is
`schema.table.column` (`Model::column_name()`), so two models whose tables
share a name in different schemas (`plugin_a.items`, `o_org1.items`) can
be joined and filtered against each other. A plain `belongsToMany` join
table lives in its source model's schema
(`Association::join_table_name()`); a join model has its own.

Schemas are a Postgres feature first; on MySQL a schema is a database, on
SQLite an attached database.

### 5.7 Side tables (`side`)

A **side table** holds more fields of a model in a table of its own, keyed
1:1 on the owner's primary key, usually in another schema and owned by
another plugin (`docs/design/extension-side-tables.md`):

```text
billing.invoices                   the owner's table
reports.billing__invoice__ext      side `reports` (id = billing.invoices.id)
crm.billing__invoice__ext          side `crm`
```

**Declaring.** `options.sides` in a `Definition` (`SideDefinition`:
`schema`, `table`, `key` (default: the owner's primary key column),
`define` (fields, as a definition's), `softDelete`, `version`, `rls`), or
`ModelExtension::side_table(SideTable::new(name, table).schema(..).column(..))`
for a plugin. Diesel-described models are `Definition`s and take
`options.sides`; a SeaORM entity takes a side through an extension.

**Model.** `Model::sides: IndexMap<String, SideTable>`. Every side field is
a field of the model, `<side>.<field>` (`reports.category`), in
`Model::fields` with `column` the side's own column (`Model::side_name`
says which side; `FieldMeta` has no field for it, so code that builds a
`FieldMeta` field by field keeps compiling); side fields come after the owner's (after foreign keys).
So everything that resolves fields by name (filters, order, keyset cursors,
inputs, gates, CSV columns) sees them as fields; only column references know
where they live (`Model::column_ref(field)`: the owner's
`schema.table.column`, or `"<side>"."<side>.<column>"`). The registry
refuses: a side name containing `.`, `?`, `[` or `]`, equal to a field, a
relationship (a CSV header could not tell them apart) or the owner's table;
a composite owner key; a side field that is a key, a geometry column, or
uses the side's key, version or soft-delete column; `softDelete` on a
non-paranoid owner; `version` on an unversioned owner.

**Reads.** A model with sides runs through `TableEntity` (a SeaORM entity
through `ExtendedEntity`, keeping its `register_schema`). A find LEFT JOINs
each side it reads as a subquery whose columns are renamed
`<side>.<column>`, so they never clash with the owner's bare columns:

```sql
SELECT "id", ..., "reports"."reports.category" AS "reports.category"
FROM "billing"."invoices"
LEFT JOIN (SELECT "id" AS "reports.id", "category" AS "reports.category", ...
           FROM "reports"."billing__invoice__ext") AS "reports"
       ON "reports"."reports.id" = "billing"."invoices"."id"
WHERE "reports"."reports.category" = $1 ORDER BY "reports"."reports.score" ASC, ...
```

A record without a side row reads that side's fields as `null`. At the top
level of a find, count, eager root or join count, a side field in the
condition reads through the join (`FilterCtx::joined`), and a count joins
only the sides its condition names (`DynEntity::count_sides`). Anywhere
else (a quantifier's or `Required`'s subquery, an include's `ON`) it reads
a correlated subquery, `(SELECT s.col FROM side s WHERE s.key =
<parent>.<owner key>)`, which needs no join and keeps the LEFT JOIN's
`null`. Order and keyset cursors take side fields like any; `Reader::order`
names a side column `<side>.<column>`. `list_eager` joins the root's sides
in the root subquery (for its condition, order and attributes) and an
include target's sides under `<path>.<side>`, decoded with the target's
row. A side with soft-delete columns is filtered by the owner's
`deletedAt` only.

**Per-request inclusion.** A side is included when the permission's
`Permission::side(model, side)` allows it (default: every side; §11.1):
reads ask `Reader::permission` (or `Reader::side_gate`, which a `Writer`
sets from `ScopeCx::permission` so its reads include what the request
does), writes ask `ScopeCx::permission`, and no permission includes every
side. `ListQuery::sides` narrows a read further (an unknown name is an
error). An excluded side is not read or written and its fields are
**absent** from rows (not `null`). Naming one of its fields in a client
filter (and nested quantifiers, `Required` and include / join-count
filters), a sort, a keyset cursor or a write input (or a write's filter) is
refused with `SIDE_NOT_INCLUDED` (`extensions: {code, model, side,
field}`), never silently dropped. `scope_where` and `extra` are not the
client's and are not checked.

**Writes**, inside the entry's transaction, as one record:

- *Create:* the owner is inserted, then one `INSERT` per side given a value,
  with the owner's key; the returned row is read back with the included
  sides. A side's `NOT NULL` field is not required on a create (a side row
  exists only once a field of it is written; declare a default).
- *Update:* only changed fields are written (D5). The owner's `UPDATE` runs
  (with the version's compare-and-swap and `updatedAt`), then each side with
  a changed field is upserted (`INSERT ... ON CONFLICT (key) DO UPDATE`,
  sea-query's `OnConflict`; on MySQL a `SELECT ... FOR UPDATE` of the side's
  key, then an `UPDATE` or `INSERT`, because `ON DUPLICATE KEY UPDATE` fires
  on any unique key and would update another record's side row when a
  unique side field clashes). A model with sides writes row by row. When
  only side fields change, the owner's row is still updated (its key set to
  itself), so the database decides (row-level security, triggers) before a
  side row is written; a row it refused leaves its sides unwritten. A write
  hook's value for a side the request excludes is written but not returned.
- *Version (§9.9):* the record's version is the owner's: it is raised even
  when only a side field changed. A side's `version` column holds the
  owner's version: written with the side's values, and raised on a side
  row not otherwise written.
- *Soft delete / restore:* the owner's `deletedAt` and `options.softDelete`
  values (one `$uuid` per delete) are written to every existing side row
  with `softDelete: true` (included or not: a delete is of the record), and
  cleared the same way by a restore.
- *Hard delete:* after the owner's row, every side row of the record is
  deleted (the side DDL's foreign key also cascades).
- *Hooks (§10.5):* one `BeforeWrite` / `AfterWrite` per record: `values` is
  flat (`<side>.<field>` keys), `after` the flat row with every side.

**DDL.** `SideTable::create_table()`: the key column typed as the owner's
key, primary key and a foreign key to the owner `ON DELETE CASCADE`; the
fields; the owner's soft-delete columns (same names and types) with
`softDelete`; `version INTEGER NOT NULL DEFAULT 0`. `TableEntity::of(m)` and
`create_table` cover the owner's own columns only.

**Elsewhere.** Gates (§11.3) treat `<side>.<field>` as a field
(`Permission::field(model, "reports.category")`). CSV headers `<side>.<field>`
and `where.<side>.<field>[op]` route to the flat field
(`csv::header::side_header`). The read cache tags a read and a write of a
model with its sides' tags (`side:<schema>.<table>`), and keys reads of a
model with sides on the sides they read. RLS (§16.3): a side's `rls`
policies are emitted for its table (compiled against the side's own
fields); an owner policy naming `<side>.<field>` compiles to `EXISTS
(SELECT 1 FROM <side table> AS _rlsN WHERE _rlsN.key = <owner>.<key> AND
...)` (a policy cannot join; a record without a side row fails it).

**Without sides nothing changes:** the statements, rows, cache keys and RLS
SQL of a model without sides are what they were.

---

## 6. Values and column types

`src/convert.rs`:

- `data_type(&ColumnType) -> DataType`: the Sequelize type a column type
  maps to (`String(n)` → `["STRING", n]`, `Integer` → `INTEGER`, `DateTime`
  / `Timestamp` / `TimestampWithTimeZone` → `DATE`, `Date` → `DATEONLY`,
  `Decimal(p, s)` → `["DECIMAL", p, s]`, `Json` → `JSON`, blobs → `BLOB`,
  enums → `["ENUM", ...]`; anything else `STRING`).
- `column_type(&DataType) -> ColumnType`: the inverse, for models without a
  typed entity (`DATE` → `DateTime`, `DATEONLY` → `Date`, `JSON`/`JSONB` →
  `Json`, `UUID*` → `Uuid`, `GEOMETRY` → `Custom("geometry(...)")`;
  unknown names → `Text`). `data_type` maps a `Custom` PostGIS type back to
  `GEOMETRY` (§6.1).
- `to_db_value(ty, &Value)`: JSON to a typed sea-query value. Integers accept
  numbers and numeric strings, booleans accept bools and integers, decimals
  parse their text, date-times use `parse_datetime` (`DateTime` /
  `Timestamp` → a naive UTC date-time, `TimestampWithTimeZone` → a UTC
  instant), dates `parse_date` (`YYYY-MM-DD`, or the date part of a
  date-time), times `parse_time` (`HH:MM`, `HH:MM:SS[.f]`), UUIDs their
  text. A value that cannot be stored fails with `cannot store <v> in a <ty>
  column`.
- `from_db_value(sea_query::Value) -> Value`: what Sequelize would hand
  gqlize. Date-times become `toISOString()` text (millisecond precision,
  `Z`), dates `YYYY-MM-DD`, times `HH:MM:SS`, decimals text with their scale,
  floats their shortest decimal form, UUIDs text, bytes lossy UTF-8.
- `driver_value(backend, data_type, v)`: a value as the backend's JS driver
  returns it. SQLite: `DECIMAL` and `BIGINT` become JS numbers. MySQL:
  `BIGINT` a number, `DECIMAL` stays text. Postgres: `BIGINT` becomes text.
- `parse_datetime(s)` accepts what `new Date(string)` accepts in practice:
  `YYYY-MM-DD`, then `T`, `t` or a space and `HH:MM:SS[.f]`, then `Z`, an
  offset (`+HH:MM`, `+HHMM`, `+HH`, after a space or not) or nothing (UTC);
  a bare date is midnight UTC. Dates and times are `time` values (§6.2).
- `ormize::js_number(f64)` writes integral values (below 2^53) without a
  fraction, as `JSON.stringify` does.

### 6.1 PostGIS geometry columns (`geometry`)

Postgres only. A geometry column is read and written as a GeoJSON value,
with the `crs` Sequelize returned:
`{"type":"Point","coordinates":[x,y],"crs":{"type":"name","properties":{"name":"EPSG:3857"}}}`.

**Declaring one.**

- In a `Definition`: `"type": ["GEOMETRY", "POINT", 3857]` (Sequelize's
  `GEOMETRY("point", 3857)`). Kind and SRID are both optional:
  `["GEOMETRY", "POINT"]`, plain `"GEOMETRY"` (any geometry, any SRID).
  The kind is any PostGIS kind in any case (`POINT`, `LineString`,
  `MultiPolygon`, `GeometryCollection`, with a `Z`, `M` or `ZM` suffix);
  `Registry::new` refuses another kind or a bad SRID
  (`` `Model.field`: `CIRCLE` is not a PostGIS geometry kind ... ``).
- On a SeaORM entity: `#[sea_orm(column_type =
  "custom(\"geometry(Point, 3857)\")", nullable)]` on an
  `Option<Json>` field (any `ColumnType::Custom` naming `geometry`,
  `geometry(Kind)` or `geometry(Kind, srid)`; case and spacing are free).
  The field's data type becomes `["GEOMETRY", "POINT", 3857]`.
- In Rust: `geometry::Geometry { kind, srid }` (`Geometry::point(3857)`,
  `Geometry::new(Some("point"), Some(3857))`), with `data_type()`,
  `column_type()` (`ColumnType::Custom("geometry(Point,3857)")`),
  `sql_type()`, and `from_data_type` / `from_column_type` / `parse_sql`.

**DDL.** `convert::column_type` maps `GEOMETRY` to the `Custom` type, so
`create_table` emits `geometry(Point,3857)` (`geometry` without a kind,
`geometry(Geometry,4326)` with only an SRID). The database needs the
extension first: `CREATE EXTENSION IF NOT EXISTS postgis` belongs in the
app's own migration; ormize never creates it.

**Writes.** The value is a GeoJSON object, or text holding one, with a
string `type`; `null` writes `NULL`. A column with an SRID drops the value's
`crs` and writes `ST_SetSRID(ST_GeomFromGeoJSON(CAST($1 AS text)), <srid>)`;
one without writes `ST_GeomFromGeoJSON(...)`, keeping the value's own `crs`
(PostGIS reads a GeoJSON without one as SRID 4326). Anything else fails:
`cannot store <v> in a geometry column: not GeoJSON`. PostGIS reports
invalid GeoJSON itself.

**Reads.** `ST_AsGeoJSON(col, 15, 2)::json`: up to 15 decimals, with the
short `crs` (`EPSG:<srid>`; none for SRID 0). `convert::driver_value`
orders its keys as Sequelize returned them: `type`, the rest, `crs` last.
Coordinates are JSON numbers (`153`, `-27.5`).

**Filters and ordering.** A geometry field takes only null checks (`eq` /
`is` with `null`, `ne` / `not` with `null`, or the field set to `null`) and
`withinDistance: {geometry, distance}`, which is `ST_DWithin(col,
<geometry>, distance)` with the geometry written as above (so in the
column's SRID) and the distance in the SRID's units (metres for 3857).
`withinDistance` needs Postgres (`gqlize: the "withinDistance" operator
requires the postgres dialect`); any other operator fails
(`` `Model.field` is a geometry column: it can only be filtered by `withinDistance` or a null check, not `<op>` ``).
Ordering by a geometry field fails (`` `Model.field` is a geometry column:
it cannot be sorted ``).

**Other backends.** `Registry::check_backend(backend)` refuses a registry
with a geometry field on SQLite or MySQL (`` `Model.field` is a PostGIS
geometry column: geometry columns need Postgres, not SQLite ``); call it
where the registry meets its connection. `DynEntity::try_create_table`
refuses the DDL, and the table entity refuses reads and writes, with the
same message (naming the table and column).

### 6.2 Dates and times (`time`, and `chrono`)

`src/dates.rs`. ormize's date and time values are `time` ones:
`sea_query::Value::TimeDate` (`time::Date`, a `DATEONLY`), `TimeTime`
(`time::Time`), `TimeDateTime` (`time::PrimitiveDateTime`, a `timestamp`,
read as UTC) and `TimeDateTimeWithTimeZone` (`time::OffsetDateTime`, a
`timestamptz`, kept at UTC). sea-query, SeaORM and Diesel are built with
their `time` support (`with-time`, `diesel/time`).

- **`chrono` feature (default).** Turns on sea-query's and SeaORM's
  `with-chrono`. A chrono value handed in (a SeaORM entity's model, a
  `sea_query::Value` from an app) is turned into its `time` value first
  (`dates::canonical`, the same instant at UTC), wherever ormize coerces,
  binds or prints a value; and a SeaORM entity field of a chrono type is set
  from the matching chrono value (`convert::flavours`, §5.4). Without it
  (`default-features = false`), no ormize code or dependency of ormize's
  own names chrono (sea-orm and sea-query without `with-chrono` do not pull
  it in).
- **SQLite text.** SQLite has no date type and compares what it stores as
  text, so the text matters. Both adapters write the text they wrote when
  ormize's dates were chrono values (`dates::sqlite_text`): `2024-03-01`,
  `09:30:00[.250]`, `2024-03-01 10:00:00[.250]` for a `timestamp`, and for
  a `timestamptz` `2024-03-01T10:00:00+00:00` (SeaORM; sqlx's spelling) or
  `2024-03-01 10:00:00+00:00` (Diesel). Fractions are chrono's `%.f`:
  nothing, or 3, 6 or 9 digits. A database written before reads, filters
  and sorts the same.
- **SeaORM entities on SQLite.** SeaORM would bind a filter's date in the
  driver's spelling for the value's Rust type (`2024-03-01T10:00:00Z` for an
  `OffsetDateTime`), which compares wrongly with the stored text; an entity
  with a date or time column therefore runs its finds, counts, inserts,
  updates and deletes on SQLite as a `TableEntity` over its columns (§5.5),
  as a geometry entity does everywhere. On Postgres and MySQL, and for
  entities without dates, SeaORM runs them as before. The entity still needs
  the SeaORM adapter.
- **MySQL.** A `timestamptz` value is bound as its UTC `DATETIME`, as
  before. (The MySQL suites were not run for this change.)

---

## 7. Filters

`filter::condition(&FilterCtx, &Model, Option<&Value>) -> Result<Condition,
OrmError>` compiles a portable `where` over field names into a sea-query
condition over columns, with the Sequelize adapter's operator semantics.
Ids in the tree are raw keys; the projection decodes global ids first
(`write::KeyTranslator::where_` on the write side).

`FilterCtx { backend, registry: Option<&Registry>, aliases: Cell<usize>,
qualifier: Option<String> }`. The registry is needed for relationship
quantifiers; `qualifier` qualifies top-level columns (a JOIN's `ON`).

### 7.1 Keys

Evaluated per key of an object, all ANDed:

1. A key that is not a field is tried, in order, as: an exposed instance
   method with `where: "column"` (its value filters that column); a custom
   `where` operator (`Methods::where_operators`; its returned object is
   compiled in its place, a non-object result adds nothing); `not` with an
   object (negated); a relationship whose value is a quantifier.
2. `and` / `or` take an array (a single object is treated as a one-element
   array; `null` is skipped). Empty member objects are dropped. An empty
   `or` is `0 = 1`; an empty `and` adds nothing.
3. A field with `null` is `IS NULL`; with an object, each operator is ANDed.
   Anything else fails (`bad filter for <field>`). An unknown key fails
   (`unknown filter field <key>`).
4. `None`, `null` and `{}` match everything; a non-object `where` fails
   (`bad where: ...`).

Values are typed for their column first: on an integer column a numeric
string becomes a number and a non-numeric string is inlined as a quoted SQL
literal (so the database reports it); on `DECIMAL` / `FLOAT` / `REAL` /
`DOUBLE` a string is inlined as a quoted literal.

On a date-time, date, time, UUID or JSON column (the column's real type:
the entity's column type when there is one, else `column_type` of the
field's data type) every compared value (`eq`, `ne`, `is`, `not`, `gt`,
`gte`, `lt`, `lte`, each `in` / `notIn` item, both `between` /
`notBetween` bounds) is bound as that column's type, converted by
`to_db_value` as a write would convert it: Postgres has no `timestamptz <
text`, `uuid = text` or `jsonb = text`, and SQLite keeps a UUID as a blob.
A `timestamptz` value compares as an instant (any offset in the input is
honoured; a naive value is UTC), never through the session's `TimeZone`. A
value that does not convert is inlined as a quoted literal, so the
database reports it (`invalid input syntax for type ...`). On Postgres a
JSON column compares as `jsonb` (`CAST(col AS jsonb) = CAST($1 AS jsonb)`:
`json` has no `=`), and `contains` / `contained` on it bind the whole value
as `jsonb`. The text operators (`like`, `startsWith`, ..., the regex
operators) take the value as text, whatever the column.

### 7.2 Operators

| Operator | SQL |
| --- | --- |
| `eq` / `ne` | `=` / `<>`; with `null`, `IS NULL` / `IS NOT NULL` |
| `gt`, `gte`, `lt`, `lte` | comparisons |
| `is` | `IS NULL`, `IS TRUE`, `IS FALSE`; any other value `=` |
| `not` | `IS NOT NULL`, `IS NOT TRUE`, `IS NOT FALSE`; any other value `<>` |
| `like`, `notLike` | `LIKE`, `NOT LIKE` |
| `iLike`, `notILike` | `ILIKE` on Postgres, `LIKE` / `NOT LIKE` elsewhere |
| `startsWith`, `endsWith`, `substring` | `LIKE 'v%'`, `'%v'`, `'%v%'`; `%` and `_` in `v` are **not** escaped (as gqlize) |
| `in` | `IN (...)`; an empty list is `0 = 1` |
| `notIn` | `NOT IN (...)`; an empty list matches everything |
| `between`, `notBetween` | first two values; missing ones are `NULL` |
| `contains`, `contained`, `overlap`, `adjacent`, `strictLeft`, `strictRight`, `noExtendRight`, `noExtendLeft`, `regexp`, `notRegexp`, `iRegexp`, `notIRegexp` | Postgres only (`@>`, `<@`, `&&`, `-|-`, `<<`, `>>`, `&<`, `&>`, `~`, `!~`, `~*`, `!~*`). `contains` / `contained` with an array inline `ARRAY[...]`; range operators with an array inline a range literal `'[a,b)'`. Elsewhere: `gqlize: the "<op>" operator requires the postgres dialect`. |

Any other operator fails with `unknown operator `<op>``. Geometry fields
take their own operators instead (null checks and `withinDistance`, §6.1).

### 7.3 Relationship quantifiers

`{rel: {some|none|every: {...}}}` on a collection, `{rel: {is|isNot:
{...}}}` on a single relationship (`parse_quantifier` requires exactly one
key). A quantifier of the wrong kind fails (`Quantifier 'x' is not valid for
<kind> relationship '<rel>'. Use one of: ...`). They compile to correlated
subqueries with aliases `_q0`, `_q1`, ...:

- `some` / `is`: `EXISTS (SELECT 1 FROM target _qN WHERE link AND inner)`;
- `none` / `isNot`: `NOT EXISTS (...)`;
- `every`: `NOT EXISTS (... AND NOT COALESCE((inner), FALSE))`; `every`
  with an empty inner matches everything.
- `belongsToMany` links through `target.key IN (SELECT other FROM join WHERE
  fk = parent.key)`.

Without a registry in the context, quantifiers fail (`relationship
quantifiers need the registry`).

---

## 8. Reads

### 8.1 `Reader`

```rust
pub struct Reader<'a> {
    pub registry: &'a Registry,
    pub backend: Backend,
    pub vary: Option<Value>,          // the cache's vary for this caller
    pub read_wrap: bool,              // reads on a read-only RLS transaction may use the cache
    pub rls_identity: Option<String>, // who reads RLS models (part of cache keys)
    pub queries: Option<Arc<AtomicUsize>>, // counts queries sent
    pub permission: Option<Arc<dyn Permission>>, // refuse denied fields (§11.3)
}
```

`Reader::new(registry, backend)` sets the rest to `None` / `false`. The
reader applies no row scope or global filter of its own: a caller merges the
scope into the `where` (`ScopeCx::where_for`, §12) before reading, or, with
`permission` set, passes it as `ListQuery::scope_where` (§11.3). The
`Writer` does this for writes.

### 8.2 `ListQuery`

```rust
pub struct ListQuery {
    pub where_: Option<Value>,          // the client's filter
    pub scope_where: Option<Value>,     // ANDed in; not the client's (§11.3)
    pub required_scope: IndexMap<String, Value>, // by `required` path; not the client's (§11.3)
    pub order: Vec<(String, bool)>,     // (field, descending)
    pub limit: Option<u64>, pub offset: Option<u64>,
    pub after: Option<Map<String, Value>>, // keyset cursor (§8.3)
    pub required: Vec<Required>,
    pub extra: Option<Condition>,       // already in column terms
    pub deleted: Deleted,               // Exclude (default) | Include | Only
    pub no_before_find: bool,
    pub no_count_hooks: bool,
    pub sides: Option<Vec<String>>,     // side tables to read (§5.7)
}
```

The condition of a read (`Reader::condition_deleted`) is: the compiled
`where`, then for a paranoid model `deletedAt IS NULL` (`Exclude`) or `IS
NOT NULL` (`Only`), then `extra`, then one `EXISTS` per `Required`
relationship (with its own `where`, `deleted` and nested requirements).

### 8.3 Ordering

`Reader::order` expands exposed-method orderings (`expand_order`: a method's
`orderBy` function or its declared column list, in the requested direction),
maps fields to columns (an unknown field fails), then adds the **primary
key ascending** as a tiebreaker unless the last entry already is the
primary key. A composite key appends every key column not already present.
A geometry field cannot be ordered by (§6.1). `Reader::order_fields` is the
same list in field terms.

**Keyset paging.** `ListQuery::after` is a cursor: the previous page's last
row's value for every field of `order_fields` (the declared order, then
the key), field-keyed; `Reader::cursor(model, order, row)` makes it. A
list (and an eager find) with a cursor reads only the rows after it in
that order: `Reader::keyset_where` turns it into a portable `where`,
`a > x OR (a = x AND b > y) OR ...` (`<` for a descending field), ANDed
into the read's condition, so its values bind as the columns' own types
(§7.2). Because the key ends every order, pages never skip or repeat a row
however many rows share a sort value. A cursor missing an ordered field,
holding one that is not ordered, or holding a `null` (databases disagree
on where nulls sort) is refused. `limit` sizes the page; `offset` still
applies (after the cursor); counts ignore the cursor. Encoding cursors for
a wire (gqlize's) is the projection's business.

### 8.4 `list` and `count`

- `list(db, model, q)`: when the read cache admits it (§14) the answer may
  come from the cache; otherwise `beforeFind` (unless `no_before_find` or no
  such hook), the query, then `afterFind`. Rows are field-keyed and
  driver-typed (`to_fields`).
- `count(db, model, q)`: `beforeCount` (sees `{where}`), the count,
  `afterCount` (sees the number; a non-integer answer keeps the original),
  unless `no_count_hooks`.
- `beforeFind` sees `{where, limit, offset}` and what it leaves is the query.
  `afterFind` sees the row array (an object answer becomes one row; anything
  else none).
- `by_pk(db, model, key)` reads with `Deleted::Include`; `by_pk_deleted`
  takes the mode. A numeric string key for an `INTEGER` / `BIGINT` /
  `SMALLINT` key becomes a number. `beforeFind` may narrow it; `afterFind`
  sees the row or `null`.
- Each query sent increments `Reader::queries` when set.

### 8.5 Eager finds and join counts

- `list_eager(db, root, q, attributes, includes)` issues Sequelize's eager
  find as gqlize does: the root rows (narrowed to `attributes`, with a
  window count column, `COUNT(1) OVER()` on SQLite and `COUNT(*) OVER()` on
  Postgres, none on MySQL; it is not returned) as a subquery,
  every `EagerInclude` LEFT (or, `required`, INNER) JOINed with all its
  columns and its `where` in the `ON`, ordered by the root's order. It
  returns one `EagerRow { root_key, rows: Vec<(path, Option<Row>)> }` per
  join row, in database order; a LEFT JOIN miss (null key) is `None`. Paths
  are `books`, `author->books`. `belongsToMany` includes are not joined
  here. No hooks run and the cache is not used.
- `count_join_rows(db, model, q, joins)` is Sequelize's `count` over JOINed
  includes: one per join row, without `DISTINCT` (a parent with three
  related rows counts three; a LEFT-joined parent with none counts one; an
  INNER-joined one zero). Count hooks run as in `count`.

### 8.6 Related rows

- `related_condition(parent, rel, row)` gives the condition linking one
  parent row to its relationship's targets (`target.fk = parent key`, or
  `target.key = parent fk` for `belongsTo`, or through the join table);
  `None` when the parent's key is null.
- `batch_link(parent, rel)` describes loading a relationship for many
  parents in one `IN (...)` query (`BatchLink { target_column, target_field,
  parent_field }`); `None` for `belongsToMany`.
- `Model::batchable_reads()` is false when the model has `beforeFind`,
  `afterFind` or `beforeCount` hooks.

### 8.7 Errors

`unknown model `X``, `model `X` has no entity`, `` `M` has no field `f` ``,
`` `M` has no relationship `r` ``, `` `M.r` has no join table ``, plus filter
and adapter errors.

### 8.8 Request batching (`Batches`)

`Batches::load(shape, link, value, load)` is a per-request DataLoader:
sibling loads with the same `shape` join one open batch (link values
deduplicated by `BatchLink::key`, so `1` and `"1"` are one link); the first
member yields to the tokio scheduler until a round adds no member, closes
the batch, runs `load(values)` once, and every member gets the rows whose
`target_field` matches its own value. A shared failure is returned to every
member. A null link value returns no rows. `ScopeCx::batches` holds one per
request; `ScopeCx::trace` records what relationship reads waited on.

### 8.9 Row conversion

`to_fields(model, column_row, backend)` produces one entry per model field
(missing columns are `null`), each through `driver_value`.
`to_columns(model, field_row)` keeps only known fields, renamed to columns.

---

## 9. Writes

### 9.1 `Writer`

```rust
pub struct Writer<'a> {
    pub registry: &'a Registry,
    pub backend: Backend,
    pub conn: &'a dyn Connection,
    pub keys: &'a dyn KeyTranslator,
    pub scope: Option<&'a ScopeCx>,
    pub args: Value, // the caller's arguments, handed to before/after and override inputs only
}
pub struct MutationArgs {
    pub apply: Option<Map<String, Value>>,
    pub create: Vec<Value>, pub update: Vec<Value>, pub delete: Vec<Value>,
    pub restore: Vec<Value>, pub select: Vec<Value>,
}
```

`MutationArgs` is `Clone + PartialEq + Serialize + Deserialize`, so it can be
shipped to a plugin's executor and back (§13). `MutationArgs::apply` is the
only source of a mutation's transforms (§10.4); `Writer::args` is never read
for them.

`KeyTranslator` (all methods default to identity; `RawKeys` is the no-op
implementation) translates the projection's keys at the points ormize
decodes them: `where_(model, tree)`, `input(model, map)` (primary and
foreign keys of an input, decoded to text as gqlize's `translateId` leaves
them), and `normalize(model, map)` (decoded keys typed for their columns).

### 9.2 `mutate`: entry order and transactions

`Writer::mutate(model, &MutationArgs) -> Result<Vec<Row>, OrmError>`:

1. If a mutation plugin claims `model` and the scope is not `direct`, the
   call goes to the plugin (§13).
2. Otherwise the entries run in a **fixed order**: every `create`, then
   every `update`, `delete`, `restore`, `select`. Creates and updates run
   with `args.apply`.
3. **Each entry runs in its own transaction** — a savepoint inside
   `ScopeCx::txn` when the request has one (an RLS request), else a
   transaction on `conn`. On success it commits and its rows are appended;
   on failure it rolls back and the error is returned at once. Entries that
   committed earlier stay committed.
4. `definition.after` runs on each committed entry's rows: a create's
   `after` receives the entry's row list (`Event::MutationCreate`); update,
   restore and select rows get `Event::MutationUpdate`, delete rows
   `Event::MutationDelete`, one row at a time. An `after` returning a
   non-object drops that row.
5. The read cache is invalidated for the model (§14), whether the call
   succeeded or not.

### 9.3 Create

`create(db, model, input, apply: Option<&Map>) -> Result<Option<Row>,
OrmError>`:

1. **Scope.** With an active scope, `Scope::Deny` → `ScopeCx::miss` (an
   error under `ScopeMiss::Throw`), else `Ok(None)`. A `Filter`'s `set` are
   forced values; its `where_` is what the created row is re-checked
   against (step 9).
2. **Inputs** (B1, `process_inputs`): fields in field order that are present
   and writable — a primary or foreign key only with `writable: true`. Then
   every `override_input` closure runs (given or not); a `Some` result
   replaces the value.
3. `keys.input`, then the forced-value check: a client value that is not
   null and differs from a forced value is refused (`denied`, §17). The
   comparison is JSON equality before `keys.normalize`, so a decoded id
   (text) never equals a numeric forced key. Then `keys.normalize`, and the
   forced values are written over the input.
4. `definition.before` (`Event::MutationCreate`); then the `apply`
   transforms given (§10.4). Nested creates are given none.
5. Empty values: nothing is inserted and no nested writes run (`Ok(None)`).
6. Timestamps: `createdAt` (unless given non-empty) and `updatedAt` are
   stamped with the current time (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
7. Sequelize `save()`: `beforeValidate`; **not-null validation**; then
   `afterValidate`, `beforeCreate`, `beforeSave` (hook output is filtered to
   model fields); insert; `afterCreate`, `afterSave`.
8. Nested relationship verbs from the raw input (§9.6).
9. At the root, the scope re-check (`assert_in_scope`, §12.4) on the created
   row. Since a `RoleBased` create scope carries its forced values as a
   `where_` too (§11.2), a `before` hook, transform or model hook that moves
   a forced value fails the create with `escape`.

Not-null validation (C7) checks every `ddl_not_null`, non-auto-increment
field except managed timestamps: an explicit `null` violates; a missing
field violates on create unless `auto_populated`. All violations are joined
with `",\n"`: `notNull Violation: <Model>.<field> cannot be null`.

### 9.4 Update

`update(db, model, entry, apply: Option<&Map>)` with `entry = {input,
where, limit}`:

1. `keys.input`, `keys.normalize`, `definition.before`
   (`Event::MutationUpdate`) on the input; `keys.where_` on the where.
2. The scoped where (`ScopeCx::write_where` for `Update`, §12.3); a denied
   scope returns no rows (after `miss`).
3. The matching rows are read (`Reader::list`, honouring `limit`).
4. Per row: `process_inputs`, then the `apply` transforms given, with the
   live row.
   - With any model hook registered and non-empty values (Sequelize
     `instance.update`): `beforeValidate`, not-null validation on the changed
     fields, `afterValidate`, `beforeUpdate`, `beforeSave` (their changes are
     written too), write the changed fields if any, `afterUpdate`,
     `afterSave`.
   - Otherwise (D5) only fields whose value differs are written (numbers
     compare numerically; a number and a numeric string compare equal), after
     not-null validation.
   - A write sets `updatedAt` and re-reads it from the database.
   - A row whose `UPDATE` the database reports as changing nothing (Postgres
     row-level security that lets the role see the row but not update it, a
     trigger) is **left out of the result** and gets no `after*` hooks and no
     nested verbs, exactly as a row outside the scope (§9.8). A row with no
     changed field is not written and stays in the result.
5. Nested verbs per row, then the scope re-check on every row.

### 9.5 Delete, restore, select

- `delete(db, model, where)`: scoped where for `Delete`; per matched row,
  `definition.before` (`Event::MutationDelete`, may only veto: its result is
  not used) and `beforeDestroy` (likewise only vetoes); a paranoid model sets
  `deletedAt` (and the returned `updatedAt`) to now, otherwise the row is
  deleted by key; `afterDestroy` may reshape the returned row. Returns the
  deleted rows; a row the database did not delete or soft-delete (0
  affected rows) is left out and gets no `afterDestroy` (§9.8).
- `restore(db, model, where)`: only for a paranoid model (else `restore is
  not available for <M>: the model does not soft delete`). Scoped where for
  `Update`, reads with `Deleted::Only`; per row `before`
  (`Event::MutationUpdate`, veto), `beforeRestore` (veto), `deletedAt =
  NULL`, `afterRestore`; then the scope re-check. A row the database did not
  restore is left out and gets no `afterRestore` (§9.8).
- `select(db, model, entry)`: scoped where for `Update`, reads with `limit`,
  then runs `entry.input`'s nested verbs on each row. It writes nothing
  itself.

**More soft-delete columns** (`options.softDelete`, `ModelBuilder::
soft_delete_column`). A paranoid model may name more fields that a delete
sets together with `deletedAt`, in the same `UPDATE`, and a restore clears
together with it (root `restore` and the nested `restore` verb alike):
field → what a delete writes there.

| Value | Written |
| --- | --- |
| `"$now"` | the delete's time (the same instant as `deletedAt`) |
| `"$uuid"` | a new UUID per delete call, shared by every row that call deletes (a deletion id) |
| `"$context.<path>"` | the request context's value at the dotted path (`$context.user.id`; `null` when missing) |
| anything else | the value as given |

The fields must be fields of the model (`deletedAt` itself is always
written), on a paranoid model; `Registry::new` refuses anything else.
Write hooks (§10.5) see the columns in `BeforeWrite::values` and may
change them (a deletion id of the app's own). A database `CHECK` that
the columns are set together is the app's to declare.

### 9.6 Relationship verbs (F)

`relationships(db, model, row, input)` visits associations in registration
order and, per association, the verbs in this fixed order: `create`,
`update`, `delete`, `remove`, `add`, `set`, `restore`, `select`. `create`,
`update`, `delete` and `add` run when truthy; the others when present and not
null. A verb's value may be one entry or a list.

Before a verb runs, its target scope is resolved (`verb_scope`): `create` is
a create; `delete` a delete; every other verb an update. A denied scope skips
the verb (after `miss`); for non-create verbs the target's read scope is
merged in. A verb's filter is the client's (through `keys.where_`) merged
with that scope.

| Verb | Behaviour |
| --- | --- |
| `create` | Target `before` on the raw entry, then a create **without** the root scope re-check; link it (hasMany: set its foreign key; belongsToMany: add a join row; belongsTo / hasOne: `link_one`); then re-read it and run the create scope re-check now that the link exists (ormize's create deferral). A hasMany / hasOne child is **written with its parent's key** (set after the C6 empty-input check, after the scope's forced values, `before` and transforms, so it wins over them; before the validate hooks, the not-null check and the insert), so a `NOT NULL` foreign key, the hooks and a database check (row-level security's `WITH CHECK`) see the linked row; the hasMany link after the insert then only runs when a create hook moved the key. A belongsTo `create` under a **create** runs before its source is written (`create_targets_first`: after the source's C6 check, before its validation): each target is created and its create scope re-checked at once, and its key goes into the source's values (the last wins; none created leaves the key null); the source's other nested verbs run after its insert as before. Under an update the source row exists, so it links with `link_one`. gqlize (Sequelize) inserts the child with a null key and links it after, which fails on a `NOT NULL` key; this is a deliberate difference. |
| `update` | Per entry `{where, input}`: the related rows matching `where`; the input goes through the target's `before` and `process_inputs` but **not** through `KeyTranslator` (F3); changed fields written; nested verbs recurse with the entry's input. |
| `delete` | Per filter: if any related row matches, nested verbs run on them with the **parent's** input, then a root `delete` of every target row matching the filter (F4; the root delete applies its own delete scope). |
| `remove` | belongsTo / hasOne: `true` unlinks (belongsTo: the source's foreign key is nulled; hasOne: the target's), `false` does nothing, anything else fails (`` `remove` on <M>.<r> takes true or false: a <kind> relationship unlinks its one row ``). hasMany: matching rows that point at this parent get a null foreign key. belongsToMany: their join rows are deleted. |
| `add` | Collections only. Matching target rows are linked (hasMany: foreign key set; belongsToMany: join rows added, `through` values written on new or existing join rows); then the link scope check. On a belongsTo / hasOne it fails (`` `add` is not available on <M>.<r>: a <kind> relationship takes `set` and `remove` ``), rolling the entry back; gqlize offers `add` on collections only. |
| `set` | belongsTo / hasOne: link the first match (or unlink). hasMany: unlink current rows not in the set, link new ones. belongsToMany: without `through`, drop links not kept and add the rest; with any `through`, clear every link then add entry by entry. Then the link scope check. |
| `restore` | Related rows (deleted included) matching the filter with a truthy `deletedAt` get `deletedAt = NULL`. No hooks. |
| `select` | Per entry `{where, input}`: nested verbs recurse on the matching related rows. |

A link write the database refuses (§9.8) leaves that row as it was: a
belongsTo parent keeps its foreign key (in the database and in the returned
row), a nested `update` target the database did not write gets none of its
own nested verbs, and multi-row link writes (`add`, `set`, `remove`,
`restore`) change only the rows the database accepts.

In through mode a `belongsToMany` link entry may be `{where, through}`.
The link scope check (`assert_link`) re-checks the update scope of whatever
row's key moved: the parent for `belongsTo`, else the targets. Adding join
rows is treated as the source's write; no target scope is re-checked.

### 9.7 CSV writes

- `write_csv(model, op, rows: &[(usize, RowArgs)], apply: Option<&Map>) ->
  Result<Vec<Row>, CsvError>` (ormize `processCsv`'s writes): `apply` is the
  upload's transforms (`CsvRequest::apply`). Plugin hand-off first (§13);
  otherwise every planned row is written **in one transaction**, in file
  order (create → `create`, update → `update` with `{input, where}`, delete →
  `delete` with `where`), creates and updates with `apply`. A row error rolls back with `CSV_ROW_FAILED`; an
  update or delete row matching nothing rolls back with `CSV_ROW_NO_MATCH`
  (`Row N: no <M> matched its key columns`). After commit the cache is
  invalidated and each written row gets `after`.
- `write_import(files, plan, ref_value)` (ormize `processCsvImport`'s
  writes): refused if any file's model is claimed by a mutation plugin (and
  the scope is not `direct`). Otherwise the files are written in plan order
  in one transaction, each with its own `request.apply`; each row's
  reference tokens are resolved to the id `ref_value(model, row)` gives the
  labelled row; a label that would name other than exactly one row fails
  (`CSV_ROW_INVALID`); errors carry the file name. After commit the cache is
  invalidated and each written row gets its model's `after`. Returns each
  file's rows as `after` returned them (a non-object drops the row), as
  `write_csv` does, and every labelled row as written. `before` / `after`
  see the writer's `args`.

### 9.8 Writes the database refuses

ormize's scope (§12) decides which rows a write matches; the database may
still refuse to change one of them (Postgres row-level security: a request
running as an RLS role whose `UPDATE` / `DELETE` policy excludes a row its
`SELECT` policy shows; a trigger). Every root update, delete and restore
writes row by row and reads the database's affected-row count: a row the
database did not change is treated as a row outside the scope, that is,
silently left out of what the call returns (no error, not even under
`ScopeMiss::Throw`, which concerns a scope that denies the whole
operation). It never comes back as if written. `after` runs only on rows
that were written. A CSV update or delete row whose write the database
refused therefore matched nothing (`CSV_ROW_NO_MATCH`), and the upload
rolls back. Creates are unaffected: a refused `INSERT` (an RLS `WITH CHECK`)
is a database error.

### 9.9 Optimistic locking (`options.version`)

`options.version` (Sequelize's `version`) is `true` (a `version` field) or
a field's name; `Model::version` holds the field (`ModelBuilder::version`
for a SeaORM entity). A field not declared is added: `INTEGER NOT NULL
DEFAULT 0`, auto-populated. A new row is written at `0`; clients never
write the field (it is dropped from create and update inputs).

- **Every row write is a compare-and-swap.** An update (root, nested, or a
  relationship verb moving a key), a soft delete and a restore are
  `UPDATE ... SET <values>, version = <read + 1> WHERE <key> AND version =
  <read>`; a hard delete is `DELETE ... WHERE <key> AND version = <read>`.
  The rows are those the write read moments before, in the same
  transaction. If nothing changed and the row, read again, is at another
  version, a concurrent write got there first: the write fails as stale. If
  it is at the same version (or gone), the database refused it (§9.8). A
  versioned model writes row by row.
- **The version a caller names.** An update entry's `version` (`{input,
  where, version}`), `Writer::delete_at` / `restore_at`'s `version`, and in
  `mutate` a delete or restore entry `{where, version}` (only on a
  versioned model, only with exactly those keys) require every matched row
  to be at that version, else the entry fails as stale before anything is
  written. A `version` on a model without one is an error, not ignored.
- **Stale** is an `OrmError` with `code()` `STALE` (`ormize::STALE`):
  message `stale: the <Model> row <key> is at version <now>, not
  <expected>`, extensions `{code, model, key, version, expected}`. Under
  `mutate` the entry rolls back (hooks' writes included).
- An update that changes no field writes nothing and keeps the version.

---

## 10. Hooks and model code

All closures live in `Model::methods: Methods`.

### 10.1 Model hooks

`Methods::hooks: IndexMap<String, Vec<ModelHookFn>>` with
`ModelHookFn = Arc<dyn Fn(&mut Value) -> Result<(), OrmError>>`. Hooks of a
name run in order (`Model::run_hooks`); an error fails the operation. Names
the engine fires:

| Operation | Hooks, in order |
| --- | --- |
| find (`list`, `by_pk`) | `beforeFind` (query), `afterFind` (rows / row) |
| count | `beforeCount` (`{where}`), `afterCount` (number) |
| create | `beforeValidate`, `afterValidate`, `beforeCreate`, `beforeSave`, `afterCreate`, `afterSave` |
| update (root, hooked path) | `beforeValidate`, `afterValidate`, `beforeUpdate`, `beforeSave`, `afterUpdate`, `afterSave` |
| delete | `beforeDestroy` (veto only), `afterDestroy` |
| restore | `beforeRestore` (veto only), `afterRestore` |

Nested relationship writes (other than nested `create`, which runs the full
create path, and nested `delete`, which runs a root delete) do not fire model
hooks. Global hooks (`Models::global_hook`) are appended per model and
receive the model name.

### 10.2 `before` / `after`

`Methods::before` / `Methods::after` are gqlize's `definition.before` /
`definition.after` (`HookFn = Arc<dyn Fn(HookCall) -> Result<Value,
OrmError>>`; `HookCall { event, value, args, context }`; `Event` is `Query =
1`, `MutationCreate`, `MutationUpdate`, `MutationDelete`, `Output`).
`Model::after` takes the hook's `override` key when it is set and not null
(gqlize `processAfter`).

### 10.3 Methods, operators, overrides

- `class` / `instance`: `MethodFn` implementations of exposed methods,
  called with a `MethodCall { model, method, args, context, row, conn,
  registry }` (`MethodCall::reader()` gives a reader). `method_fn` wraps an
  async closure. The projection calls them; the engine does not.
- `where_operators`: value → portable `where` (§7.1).
- `order_by`: an exposed method's sort function (§8.3).
- `override_output` / `override_input`: `override.<field>.output` /
  `.input`. The writer runs `override_input` (§9.3); `override_output` is the
  projection's.
- `inputs`: an exposed method's `input`, reshaping a root list's
  `{where, limit, offset}` (the projection's).

### 10.4 Transforms

`Methods::transforms` are instance-method transforms (gqlize
`expose.instanceMethods.mutations`, offered as `apply`). The transforms to
run are an object of transform name → arguments, passed explicitly:
`MutationArgs::apply` for `mutate`, the `apply` argument of `write_csv`,
`create` and `update`, and each file's `CsvRequest::apply` for
`write_import`. `Writer::args` is never read for them. `null` and `false`
skip a transform, `true` means `{}`. A name without an implementation
fails (`ormize: instance-method transform "<M>.<name>" is exposed but the
model declares no such instance method.`). On a create the transforms see and
write the values; on an update they see the live row and what they write
joins the values. Transforms run only on root creates and updates (never
on nested relationship writes).

### 10.5 Write hooks (`hook`)

Async hooks around every row write, on the connection the write runs on.
Under `mutate`, CSV uploads and imports that is the entry's transaction (a
savepoint in a request's RLS transaction), so what a hook writes (audit
log, revisions, numbering, search rows) commits or rolls back with the
record, and a hook's error rolls the entry back. A direct `Writer::create`
/ `update` / `delete` / `restore` runs on the `db` it is given: pass a
transaction for atomicity.

```rust
pub trait WriteHook: Send + Sync {
    fn before_write<'a>(&'a self, w: &'a mut BeforeWrite<'_>) -> BoxFut<'a, Result<(), OrmError>>;
    fn after_write<'a>(&'a self, w: &'a AfterWrite<'_>) -> BoxFut<'a, Result<(), OrmError>>;
}
```

Both default to doing nothing; `hook::before_write(|w| Box::pin(async move
{ .. }))` and `hook::after_write(..)` wrap a closure. `BeforeWrite` and
`AfterWrite` carry `db`, `registry`, `model`, `op` (`WriteOp::Create`,
`Update`, `Delete`, `Restore`), `soft` (a delete that stamps the
soft-delete columns), the request `context` and the operation's `args`.
`BeforeWrite` adds `current` (the row as read; none for a create) and
`values`: the field-keyed values about to be written (every value of a
create, the changed fields of an update, the soft-delete columns of a soft
delete or restore, nothing for a hard delete), which the hook may change
(keys that are not fields are dropped). `AfterWrite` adds `before` and
`after`: the row as the database now holds it, read back by key on the
same connection (none after a hard delete).

- **When.** `before_write` runs after the Sequelize-style hooks
  (`beforeCreate` / `beforeUpdate` / `beforeSave`, …) and right before the
  statement; `after_write` right after it, before `afterCreate` /
  `afterUpdate` / `afterSave` / `afterDestroy` / `afterRestore`.
- **Which writes.** Root and nested creates, updates, soft and hard
  deletes, restores, and the key writes relationship verbs make (`set`,
  `add`, `remove`, nested `restore`; `belongsToMany` join rows are not
  model rows and run no hooks). A write the database refuses (no row
  changed) runs no `after_write`.
- **Where registered.** `Registry::write_hooks` (every model; `Models::
  write_hook` for SeaORM registries) runs first, then
  `Methods::write_hooks` (`ModelBuilder::write_hook`,
  `ModelExtension::write_hook`), each in order.
- **Cost.** A model with any write hook writes row by row (a multi-row key
  update becomes one `UPDATE` per row) and reads each written row back;
  without hooks, statements are as before.

---

## 11. Permissions

### 11.1 The bag

`permission::Permission` is gqlize's `options.permission`. Every method
defaults to allow / unscoped:

- **Build-time gates** (the projection decides which schema elements
  exist): `model`, `query`, `mutation`, `mutation_create`, `mutation_update`,
  `mutation_delete`, `mutation_restore`, `query_deleted`, `mutation_csv`,
  `query_csv`, `query_extension`, `mutation_extension`, `field`,
  `relationship`, `query_class_methods`, `mutation_class_methods`,
  `query_instance_methods`, `mutation_instance_methods`,
  `mutation_create_input`, `mutation_update_input`.
- **Side tables:** `side(model, side)`, whether the request includes a
  side table (§5.7); reads ask the reader's bag, writes the scope's.
- **Resolution time:** `scope(model, ScopeOperation, &Context) -> Scope` and
  `has_scope()`. `Scope` is `Unscoped` (default), `Deny`, or `Filter {
  where_, set }` (`set`: values forced onto a created row).

`Gates(Option<&dyn Permission>)` wraps an optional bag with utilize's gate
helpers; without a bag everything is allowed. `Gates::field` always allows
`id`; `field_exposed` also honours `ignoreFields`.

The `id` exemption is intended: it is utilize's `isFieldAllowed`, which
keeps a model's Relay identity on every object type whatever the bag says,
and the conformance goldens depend on it. `Gates::field` goes by name, as
gqlize does: it exempts a field called `id` (Sequelize's default primary
key), and a model with a non-key field called `id` cannot deny it.
ormize's own refusals (§11.3) also exempt a primary key of any name
(`Gates::field_of(&Model, field)`): filtering or sorting on a row's
identity is never refused, whatever the key is called.

### 11.2 `RoleBased`

`RoleBased::new(role, rules, RoleBasedOptions)` compiles gqlize's
`createRoleBasedPermissions`. Options: `default_deny` (default **true**),
`defaults` (deep-merged *under* the role's rules with npm `deepmerge`
semantics: objects merge, arrays concatenate), `principal` (default: the
first object among `context.user`, `context.principal`, `context.req.user`,
`context.request.user`). `RoleBasedOptions::from_json` reads
`{defaultDeny, defaults}`. An unknown role compiles to no rules. Keys nothing
reads are logged with `tracing::warn!`.

Gate decisions: each gate has a key chain (for example `mutationCreateInput`
falls back to `field`; `queryExtension` to `extensions`). The first key
present that decides (`"allow"` / `"deny"` at the top, under the model, or
under the model's member) wins; nothing deciding means `!default_deny`.

Side tables (§5.7): `rules.sides` decides `Permission::side` like a
two-name gate (`"deny"`, `{Invoice: "deny"}`, `{Invoice: {reports:
"deny"}}`), except that a role without a `sides` key includes every side,
whatever `default_deny` says.

Scope leaves (`rules.scope`): `"deny"`, `"none"` / `"allow"` (unscoped), or
per model a leaf or an operation map (`read`, `write`, `create`, `update`,
`delete`; the most specific key wins, `write` covers non-read operations, a
map without the asked key is unscoped). Without a principal, any leaf other
than `none` / `allow` denies. Leaves:

| Leaf | Result |
| --- | --- |
| `{own: field \| {field, from}}` | `field = principal[from ?? "id"]`; on create the value is also forced (`set`), the `where` staying as what the created row is re-checked against; a missing principal value denies |
| `{tenant: ...}` | as `own`, `from` defaulting to `tenantId` |
| `{group: ...}` | `field IN principal[from ?? "groupIds"]`; missing or empty denies |
| `{any: [...]}` | denying branches dropped; none left denies; an unscoped branch makes it unscoped; otherwise the `where`s ORed. On a create the `set` of the **first** live branch that forces values is forced (rule order), and the created row must satisfy the OR (§12.4), so a scoped `any` never creates unscoped. A client value that disagrees with the forced one is refused even when another branch would allow it. |
| `{all: [...]}` | any deny denies; `where`s ANDed, `set`s merged |
| `{not: leaf}` | the inner leaf (compiled as `read` on create) negated; deny stays deny |
| `{via: "a.b", match: {...}}` | a `__via` marker (§12.5); `$principal.<key>` values read the principal (missing denies) |

### 11.3 Refusing denied fields

A field or relationship the bag denies (`field`, `relationship`) is
refused, not dropped, when a client's filter or sort names it: an
`OrmError` with `code()` `FORBIDDEN_FIELD` (`ormize::FORBIDDEN_FIELD`),
message ``Not permitted: `<Model>.<field>` cannot be used in a <filter |
sort>.``, extensions `{code, model, field, use}`. It is opt-in, and
nothing changes without it:

- **Reads.** `Reader::permission` set: `list`, `count`, `list_eager` and
  `count_join_rows` check `ListQuery::where_`, `order` and each
  `Required::where_` (and the required relationship itself) before
  anything runs, so a keyset cursor (§8.3) can only be over permitted
  sorts. `ListQuery::scope_where` carries a filter that is not the
  client's (a row scope, which may well name a field the client cannot
  see): ANDed in, never checked, not shown to `beforeFind` /
  `beforeCount`. `extra` is not checked either. A required relationship's
  scope goes in `ListQuery::required_scope`, keyed by its path in
  `required` (`assignee`, `assignee.team`): ANDed into that
  `Required::where_` after the check, never checked itself. (`Required`
  cannot carry it: gqlize-rs builds it field by field.) A path that names
  no required relationship is an error.
- **Writes.** `Permission::refuse_denied_fields()` (default `false`) on the
  request's bag (`ScopeCx::permission`): the client's `where` of an
  update, delete, restore and select, and of every nested verb (against
  its target), is checked after its keys are decoded and before the scope
  is merged in.
- **What counts as naming a field.** `permission::check_where` walks `and`
  / `or` / `not`, follows relationship quantifiers into their target
  (refusing a denied relationship), and checks an exposed method's `where:
  "column"` as its column. `permission::check_order` checks the fields an
  order expands to (an exposed method's `orderBy` as its columns); the key
  tiebreaker ormize appends is not the client's. A custom `where` operator
  is checked as the filter it expands to (as is the side-table check,
  §5.7); `__via` scope markers are not client fields. Both follow
  `Gates::field_of`, so `id` and the primary key are always allowed.

A projection that builds its schema from the same gates never lets a
client name a denied field; this is for callers whose filters arrive as
data (an API over ormize without a schema, a permission decided per
request).

---

## 12. Row scopes

### 12.1 `ScopeCx`

One per request (`src/scope.rs`):

| Field | Meaning |
| --- | --- |
| `permission`, `context` | The bag and the request context |
| `on_miss` | `ScopeMiss::Silent` (default) or `Throw` |
| `filters` | Set by the host when some model declares global filters |
| `bypass` | Global filters lifted for this request (ormize `withoutFilters`) |
| `txn` | The request's transaction when Postgres RLS applies; writes open savepoints in it |
| `batches` | The request's `Batches` (§8.8) |
| `read_wrap` | The request's transaction only reads, so the cache may serve it |
| `rls_identity` | `RlsConfig::identity` for the request |
| `after_commit` | Cache tags written on `txn`, to invalidate again once it commits |
| `queries`, `trace` | Query counting and relationship-read tracing |
| `direct` | This request executes a write a plugin handed off (§13) |

`ScopeCx::new(permission, context)` sets everything else to defaults.
`active()` is true when `filters` is set or the bag `has_scope()`.

### 12.2 Global filters

`global_filters(registry, model, op)` (ormize `resolveGlobalFilters`): none
when `filters` is off or for a create; otherwise every filter of the model
not in `bypass` whose `operations` include `op` (no list means all three),
merged with `merge_where`.

### 12.3 Resolution and merging

- `resolve(registry, model, op)`: the bag's scope, with `__via` markers
  resolved (§12.5); no bag is `Unscoped`.
- `where_for(registry, model, op) -> Result<Result<Option<Value>, ()>,
  OrmError>`: `Err(())` when denied; otherwise global filters merged with the
  scope's `where`.
- `write_where(registry, model, op, user)` (`scopedWriteWhere`): `user AND
  read-scope AND op-scope`, or `None` when either scope denies.
- `merge_where(user, scope)`: `{and: [user, scope]}`, either side optional;
  scope logical keys are lower-cased.
- `miss(model, op)`: an error (`denied`) only for a non-read operation under
  `ScopeMiss::Throw`; otherwise the denied write silently matches nothing.

### 12.4 Re-checks after a write

`assert_in_scope` (ormize `assertRowsInScope`) re-counts the written rows
(by primary key) under the read scope (not for creates) and the operation's
scope (for a create, the scope's `where_`, which for `RoleBased` includes
its forced values). If fewer rows are found than were written, or either scope now
denies, the write fails with `escape` and its entry rolls back. On a create,
quantifiers over the created rows' own model exclude those rows
(`exclude_rows`, ormize `excludeRowsFromQuantifiers`).

### 12.5 `__via` markers

`resolve_via` turns `{__via: {path: [rel, ...], match: {...}}}` into nested
`some` (collections) / `is` (single) quantifiers along the association path;
an unknown relationship fails (`via path: relationship 'r' does not exist on
model 'M'.`). Quantifiers already present are resolved against their target.

---

## 13. Plugins

`src/plugin.rs`. A host registers plugins on the registry
(`Registry::plugins`, or `Models::mutation_plugin`); every engine over the
registry (gqlize, temporalize) honours them.

```rust
pub struct MutationCall { pub model: String, pub args: MutationArgs, pub context: Value }
pub struct CsvCall { pub model: String, pub op: CsvOperation, pub rows: Vec<(usize, RowArgs)>, pub apply: Option<Map<String, Value>>, pub context: Value }
pub trait MutationPlugin: Send + Sync {
    fn claims(&self, model: &str) -> bool;
    fn mutate(&self, call: MutationCall) -> BoxFut<'static, Result<Vec<Row>, OrmError>>;
    fn csv(&self, call: CsvCall) -> BoxFut<'static, Result<Vec<Row>, OrmError>>; // default: refuse
}
#[derive(Clone, Default)] pub struct Plugins { pub mutation: Option<Arc<dyn MutationPlugin>> }
```

Rules:

- **Claiming.** When `plugins.mutation` is set, `claims(model)` is true and
  the writer's `ScopeCx::direct` is false (or there is no scope),
  `Writer::mutate` builds a `MutationCall` (the arguments unchanged, the
  scope's context or `null`) and returns the plugin's answer: no
  transaction, no scope check, no `before` / `after`, no write here. The
  cache is invalidated for the model afterwards.
- **Direct writes.** The plugin's executor runs the same `Writer` with
  `ScopeCx::direct = true`; its writes go to the database instead of back to
  the plugin. This is the only way a claimed model is written by ormize.
- **CSV uploads.** `Writer::write_csv` on a claimed model calls
  `MutationPlugin::csv` with the planned rows. The default implementation
  refuses (`CSV uploads to <M> are not supported: its writes run
  elsewhere`), so a claimed model's writes never bypass the plugin. The
  executor is expected to run `Writer::write_csv` with `direct` set and
  `call.apply` as its `apply` (it writes in one transaction and reports a
  row matching nothing). A `MutationCall` carries its transforms in
  `args.apply`.
- **Multi-file imports** touching a claimed model are refused (`a CSV import
  into <M> is not supported: its writes run elsewhere`): their cross-file
  references cannot be handed off.
- Only `mutate`, `write_csv` and `write_import` consult the plugin. The
  lower-level `create`, `update`, `delete`, `restore`, `select` and
  `relationships` do not, and nested relationship verbs inside an unclaimed
  model's mutation write claimed target models directly.
- Permissions are the other plugin-shaped interface: `Permission` is what a
  host implements, whether a role bag or an external authorization service.

---

## 14. The read cache

`src/cache.rs` (ormize `read-cache`, gqlize `options.cache`); off unless
`Registry::cache` is set.

### 14.1 Store and options

```rust
pub trait CacheStore: Send + Sync {
    fn versions<'a>(&'a self, tags: &'a [String]) -> StoreFuture<'a, Vec<u64>>;
    fn get<'a>(&'a self, key: &'a str) -> StoreFuture<'a, Option<String>>;
    fn set<'a>(&'a self, key: &'a str, value: String, ttl: Duration) -> StoreFuture<'a, ()>;
    fn invalidate<'a>(&'a self, tags: &'a [String]) -> StoreFuture<'a, ()>;
    fn clear(&self) -> StoreFuture<'_, ()>;
}
```

`MemoryCacheStore::new(max_entries)` (default 1000, minimum 1) is an
in-process LRU with per-entry expiry. `CacheOptions::new(store)` defaults:
`ttl` 60 s, `max_entry_size` 1 MiB (0 = unlimited; larger results are
returned but not stored), `exclude` (model names), `exclude_if` (predicate
on `CacheRequest { model, operation }`), `hooks: HookPolicy::Bypass`,
`dedupe: true`, `vary: None`.

### 14.2 Invalidation by generation

Each tag (a model name, or `join:<table>` for a model-less join table) has a
counter in the store. An entry's key is the SHA-256 of the read's shape plus
the counters of every tag it depends on; a write bumps counters, so old
entries are never looked up again and age out. A host writing behind the
model layer calls `ReadCache::invalidate` or `clear`.

- `read_tags(registry, model, q)`: the model, every model its `where`
  relationship filters and required relationships reach (with join tables
  and through models), and, when `extra` is set, every plain join table. A
  `where` key it cannot account for tags **everything**.
- `write_tags(registry, model)`: the model and, transitively, every target
  and registered through model its associations reach, plus their join
  tables. `Writer::invalidate_cache` bumps these after every `mutate`,
  `write_csv` and `write_import`, and records them in
  `ScopeCx::after_commit` when the write ran on the request's transaction.

### 14.3 Admission

A `list` / `count` uses the cache only when all hold:

- the connection is not in a transaction, or `Reader::read_wrap` is set;
- `vary` is not configured, or the reader has a `vary`;
- `ReadCache::admits`: the definition's `cache` is not `false`, the model is
  not excluded, `exclude_if` does not exclude it, and (under `Bypass`) it has
  no find hooks (`beforeFind` / `afterFind`; for counts `beforeCount` /
  `afterCount`). A count with `no_count_hooks` is admitted as a find. The TTL
  is the definition's `cache.ttl` (ms) or the instance TTL.

The shape covers the operation, model, `where`, order, limit, offset,
required, extra, deleted, hook flags, `vary`, and the RLS identity when any
tagged model has RLS enabled.

### 14.4 Behaviour

- With `dedupe`, concurrent identical misses share one fetch (a
  `tokio::sync::OnceCell` per key); each caller decodes its own copy. A
  failed or unencodable shared fetch makes the others fetch for themselves.
- A failing store never fails a read: errors are logged (`tracing::warn!`)
  and the read is a miss; failed stores and invalidations are logged too.

---

## 15. CSV

`src/csv/` (ormize `src/csv`, `engine/csv.ts`, `engine/csv-import.ts`).

### 15.1 Limits and writing

- `CsvLimits { max_rows: 1000, max_bytes: 5 MiB, max_files: 10,
  max_columns: None, max_cell_bytes: None }` by default.
  `resolve_limits(instance, definition)`: no instance limits means no CSV; a
  definition `false` opts out; an object overrides `maxRows` / `maxBytes`.
  `max_files`, `max_columns` and `max_cell_bytes` are instance-wide only.
- `write_csv(columns, rows, delimiter, header)`: RFC 4180 quoting (a cell
  containing the delimiter, a quote, CR/LF, or leading/trailing whitespace
  is quoted), CRLF line ends, `\N` for NULL, an empty cell for an absent
  value, numbers as JS `String(n)`. The delimiter must be one character other
  than a quote or line break (`CSV_UNSUPPORTED`).
- `write_csv_with(columns, rows, &CsvWriteOptions)` is `write_csv` with
  options, each defaulting to `write_csv`'s behaviour: `delimiter`, `header`
  (default `true`), `null` (`CsvNull::Marker` writes `\N`, `CsvNull::Empty`
  an empty cell), `line_ending` (`LineEnding::CrLf` or `Lf`) and
  `formula_guard` (default `false`). With the guard on, a cell (the header
  included) starting with `=`, `+`, `-` or `@` after any leading whitespace,
  or with a tab or CR, gets a leading `'` before it is quoted (OWASP CSV
  injection; `is_formula`, `guard_formula`). A negative number is guarded
  too.

### 15.2 Reading

`read_csv(upload, limits, delimiter) -> Result<CsvTable, CsvError>` follows
csv-parse as ormize configures it (BOM, one-character delimiter, empty lines
skipped, record delimiter discovered from the first line end), down to its
messages. The upload is a JSON value: text, a list of text chunks, or bytes
as `{"$base64": ...}`, possibly under graphql-upload `stream` / `promise`
wrappers. Rules: a byte count past `max_bytes` → `CSV_TOO_LARGE`; more than
`max_rows` records → `CSV_TOO_MANY_ROWS`; header names are trimmed, and a
blank or repeated header → `CSV_HEADER`; no header → `CSV_HEADER`; parse
failures → `CSV_PARSE` (or a plain error for csv-parse codes without the
`CSV_` prefix). Cells: empty cells are omitted; `\N` is NULL.

The same reader over other inputs and options (`CsvReadOptions { delimiter,
null, record_delimiter, relax_quotes }`, defaulting to `read_csv`'s):

- `read_csv_with(upload, limits, &options)`: the JSON upload value.
- `read_csv_bytes(&[u8], limits, &options)`: bytes the caller holds.
- `read_csv_reader(impl io::Read, limits, &options)`: read no further than
  one byte past `max_bytes`; a read failure is `CSV_UNSUPPORTED`.

With `null: CsvNull::Empty` every column is in the row, an empty cell
(quoted or not) is NULL and `\N` is plain text.

`record_delimiter` says what ends a record outside quotes.
`RecordDelimiter::FirstLineEnding` (the default, csv-parse's) takes the
first line ending in the input (`\r\n`, `\n` or `\r`) as the only one;
another ending is data, and after a closing quote it is `Invalid Closing
Quote`. `RecordDelimiter::Any` ends a record at any of `\r\n`, `\n` or
`\r`, mixed freely, so Excel's `\r\n` records with `\n` in quoted cells
read, as do files that change endings between records. In either mode a
line ending inside a quoted field is data, kept as written (a `\r\n` stays
two bytes and counts toward `max_cell_bytes` as two), and a blank line is
skipped. `line` counts every `\n` and lone `\r`; under `Any` a `\r\n` is one
line in quotes too, where csv-parse counts two.

`relax_quotes: true` is csv-parse's `relax_quotes`: a quote inside an
unquoted field is data (`5" screen`, `12"`), where the default fails with
`Invalid Opening Quote`; and a quoted field whose closing quote is followed
by more text is kept as written, both quotes included (`"5" screen` reads
`"5" screen`), where the default fails with `Invalid Closing Quote`. Only a
quote at the start of a field opens a quoted field, so in `5"x,y"` the comma
still separates two fields. Off by default.

Caps, each off (`None`) by default: a record with more than `max_columns`
fields (the header included) → `CSV_TOO_MANY_COLUMNS`; a cell longer than
`max_cell_bytes` bytes once unquoted → `CSV_CELL_TOO_LONG` (with `row` and
`column` in a data row, `Header column N is longer…` in the header). Both
stop the parse where they occur.

A read or limit `CsvError` carries the counts behind it in `detail()` (`CsvDetail`),
so a caller can word its own message: `record` (the data row, 1-based, the
header excluded), `line` (the input line, csv-parse's count), `fields` and
`header_fields` (a record of the wrong length; `fields` for
`CSV_TOO_MANY_COLUMNS`), and `limit` (`CSV_TOO_LARGE`, `CSV_TOO_MANY_ROWS`,
`CSV_TOO_MANY_FILES`, `CSV_TOO_MANY_COLUMNS`, `CSV_CELL_TOO_LONG`). `row` is
set only where gqlize sets it, as it goes on the wire; `data_row()` is `row`,
else `detail().record`.

### 15.3 Headers and cells

`header::parse_header` reads a header as a path (`owner.create.name`,
`tags.add[1].label`, `where.rank[gte]`); `?` may stand in for `.`; a trailing
`[op]` / `[Op.op]` names an operator. `@ref` is the import label column and
`….@ref` a reference column; `where.` prefixes a match column. Cell readers
`csv_number`, `csv_boolean`, `csv_json`, `csv_list` (JSON array or `a|b|c`)
are for the surface that types cells.

### 15.4 Planning an upload

`plan(model, limits, primary_keys, op, request) -> Vec<(usize, RowArgs)>`
reads the file, splits columns, checks them, and converts every row before
any write:

- `CsvOperation` is `Create`, `Update` or `Delete` (restore and select are
  JSON-only).
- `columns_for`: a create takes every column as input and refuses `where.`
  columns. Update / delete keys are the requested keys plus `where.` columns,
  or the primary keys; a key column missing from the header, a model without
  a primary key, a delete with non-key columns, and an update with no input
  column and no `apply` transform are `CSV_HEADER` errors.
- The surface (`CsvRows`) refuses columns (`check_columns`) and converts each
  row's cells to `RowArgs { input, where_ }` (`to_args`).
- `plan_row`: an empty key cell, or an update / delete whose keys produced
  no filter, is `CSV_ROW_INVALID`.

### 15.5 Multi-file imports

`plan_import(files, max_files, limits, primary_keys) -> ImportPlan`:

- Refused when CSV is off (`max_files: None`), with no files, or with more
  than `max_files` (`CSV_TOO_MANY_FILES`). File names must be unique. Each
  file must create or update.
- Labels (`@ref` cells) are unique across the import. A reference names an
  existing label, of the model `CsvRows::ref_target` expects, and within one
  file only an earlier row.
- Files are ordered so referenced files come first, otherwise in the given
  order; a cycle is `CSV_HEADER`.
- References become tokens `\0csv-ref:<uuid>:<label>` (joined with `|` for
  several). `resolve_tokens` swaps each token for the id at write time; a
  field holding more than one token is `CSV_ROW_INVALID`.

The writes are `Writer::write_csv` / `write_import` (§9.7).

---

## 16. Postgres row-level security

`src/rls/` ports gqlize's RLS (RFC `docs/rfc-row-security.md` §6). Output is
meant to be byte-identical to gqlize's; `tests/rls.rs` checks it (§20).

### 16.1 Declarations

`ModelOptions::rls: Option<RlsOptions { enabled, force (default true),
policies: IndexMap<String, RlsPolicyDeclaration> }>`. A declaration has `as`
(`permissive` default / `restrictive`), `for` (`all` default, `select`,
`insert`, `update`, `delete`), `to` (one role or several; `PUBLIC` by
default), `using`, `withCheck`. Builders: `RlsOptions::enabled()`,
`.policy(key, decl)`, `.no_force()`; `RlsPolicyDeclaration::new(cmd)`,
`.restrictive()`, `.to(..)`, `.using(..)`, `.with_check(..)`.

Markers inside policy `where`s:

- `rls::setting(name, type)`: name must match `[a-z_][a-z0-9_.]*`, type one
  of `text`, `uuid`, `integer`, `int`, `bigint`, `boolean` or their `[]`
  forms; compiles to `(SELECT nullif(current_setting('<name>', true),
  '')::<type>)` (array types split with `string_to_array(…, ',')`).
- `rls::sql(text)`: a raw SQL fragment emitted verbatim.

### 16.2 Policy compiler

`PolicyCompiler::new(registry, schema)`; `compile_expression(model, expr)`
turns a `using` / `withCheck` (a portable `where` or SQL fragment) into SQL:

- `__via` markers resolve into `is` / `some` chains.
- Logical keys are case-insensitive; `not` → `NOT (...)`, `and`/`or`
  parenthesized. Columns are `"table"."column"`.
- A bare value is `=`; operators `eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`,
  `notIn` (a list → `IN (...)`, a setting → `= ANY(...)`), `eq` with an array
  setting (`= ANY`), `is`, `isNot`, `like`, `iLike`, `between` (needs a
  pair). Any other operator fails, listing the supported ones.
- Quantifiers become correlated `EXISTS` subqueries with `_rls<n>` aliases;
  `every` with an empty inner is `TRUE`. A hop that reaches a table with RLS
  enabled (directly or through nested hops) is compiled into a `SECURITY
  DEFINER` hop function named `gqlize_rls_<first 16 hex of sha256(type \n
  body)>`, called as `COALESCE(parent.col IN (SELECT * FROM fn()), FALSE)`;
  this avoids policy recursion in Postgres.
- `belongsToMany` quantifiers fail (`RLS policy: belongsToMany relationship
  'r' is not supported yet.`).

### 16.3 DDL

- `compile_model_policies(compiler, model, table, rls)`: per policy, name
  `<table>_<key>`, `USING` (not for `insert`), `WITH CHECK` (for `all`,
  `insert`, `update`; defaults to `using`), the full `CREATE POLICY` text
  and its SHA-256.
- `generate_rls_sql(registry, RlsSqlOptions { manage_roles, function_owner,
  schema })` (`gqlize rls:sql`) prints an idempotent script: `BEGIN`, an
  advisory lock; optionally `CREATE ROLE ... NOLOGIN` for missing roles; a
  check that the hop-function owner (`function_owner`, else the connection's
  role) is a superuser or has `BYPASSRLS`; each hop function created if
  missing (`LANGUAGE sql STABLE SECURITY DEFINER` with a pinned
  `search_path`), its other grantees revoked, ownership moved to
  `function_owner` when set, `EXECUTE` revoked from `PUBLIC` and granted to
  the roles of the policies that call it; per enabled model:
  `ENABLE` (and `FORCE`) row level security, a restrictive marker policy
  `<table>__gqlize_rls_marker`, each policy created / left alone / altered /
  dropped and recreated according to the hash in its `gqlize:managed:`
  comment (a same-named policy not created by gqlize raises an exception),
  stale managed policies dropped; finally unused `gqlize_rls_*` functions
  dropped, then `COMMIT`.
- A model with its own `schema` (§5.6) is named `"schema"."table"` in its
  `CREATE POLICY ... ON`, `ALTER TABLE`, `DROP POLICY`, `COMMENT ON POLICY`
  and `'"schema"."table"'::regclass` lookups, and quantifiers into it read
  it qualified. A model without one is printed as gqlize prints it
  (unqualified even with `RlsSqlOptions::schema`), so the goldens hold.
- `deleted_at_warnings(registry, soft_delete_flag)`: without a soft-delete
  flag, one warning per policy on a paranoid model whose filter-vocabulary
  expression mentions `deletedAt` (RFC §6.8).
- `syncRowSecurity` (reconciling against a live database) is not ported;
  running the script does the same inside Postgres.

### 16.4 Role rules to policies

`compile_rls_policies(rules, CompileRlsPoliciesOptions { db_role, settings,
setting_types })` (utilize `compileRlsPolicies`, RFC §6.3) turns the same
rules tree `RoleBased` reads into `{model: {policy: declaration}}`: per role
and model, `<role>_read` (select, `using`), `<role>_insert` (`withCheck`),
`<role>_update`, `<role>_delete`, each from the operation's leaf (`write`
covering non-read operations). `"deny"` produces no policy, `none` / `allow`
`TRUE`; `own` / `tenant` / `group` / `via` / `any` / `all` / `not` compile to
the filter vocabulary with `$principal.<key>` values as settings
(`settings[key]`, typed by `setting_types[key]`, else `uuid` / `uuid[]` for
`group`). A principal key without a settings entry fails.

### 16.5 Runtime

- `RlsTransaction::begin(settings, role, soft_delete_flag)` returns the
  statements a transaction starts with: `SELECT set_config($1, $2, true)` per
  setting (values always bound, never interpolated) and `SET LOCAL ROLE
  "<role>"`. Setting and role names are validated. No role means no identity
  (`has_identity()` false).
- `SettingValue` renders arrays comma-joined (null items empty), numbers as
  JS `String(n)`, null as `null`, objects as `[object Object]`.
- `raise_soft_delete_flag()` returns `set_config(flag, 'on', true)` once per
  transaction, only with an identity and a configured flag.
- `reset_statements(names)`: `RESET ROLE`, then each setting back to `''`.
- `validate_config(bypass_role, soft_delete_flag)` checks the adapter
  options.
- `RlsConfig { role, settings, soft_delete_flag }`: `identity(context)` (the
  role and settings as a string, part of cache keys) and `begin(conn,
  context)` (opens a transaction on `conn` and runs the start statements).
  `RlsConfig::begin` does not keep the `RlsTransaction`, so raising the
  soft-delete flag is left to the caller.
- Everything is transaction-scoped; session-level `SET` is never used.

---

## 17. Errors

### 17.1 Types

| Type | Where | Shape |
| --- | --- | --- |
| `OrmError` | Everything at runtime | `{ message: String, extensions: Option<Map> }`; `msg(..)`, `with_extensions(..)`; `Display` is the message. `Clone + PartialEq`. |
| `DefinitionError` | Building a registry | `DefinitionError(String)` |
| `RlsError` | `rls` (gqlize's `ScopeConfigurationError`) | `RlsError(String)` |
| `CsvError` | `csv`, `write_csv`, `write_import` | `{ code, message, row, column, file, cause_code, counts }`; `code` is `""` for a plain error (`is_plain`); `detail()` is the `CsvDetail { record, line, fields, header_fields, limit }` behind it (§15.2) |

`OrmError::code()` reads a `code` extension. Codes ormize sets: `STALE`
(§9.9), `FORBIDDEN_FIELD` (§11.3), `SIDE_NOT_INCLUDED` (§5.7).

Messages follow gqlize / ormize wording where one exists, so the projection
can pass them through.

### 17.2 Representative messages

| Message | When |
| --- | --- |
| `model `X` is defined twice` | Duplicate model name |
| `relationship `S.r` targets `T`, which is not defined` | Unknown relationship target (definitions) |
| `relationship `S.r`: belongsToMany needs `through`` | Missing `through` |
| `Global filter 'n' on 'M' has an empty or missing 'where'.` / `... lists operation 'x'. Only 'read', 'update' and 'delete' are valid; 'create' has no rows to filter.` | `validate_filters` |
| `model `M` is paranoid but its entity has no `deletedAt` / `deleted_at` column` | SeaORM description |
| `Not permitted: '<op>' on '<M>' is out of scope for this principal.` | `scope::denied` (`ScopeDeniedError`): `miss` under `Throw`, a forged forced value |
| `Not permitted: this '<op>' would leave a '<M>' row outside the scope this principal may reach.` | `scope::escape` (`ScopeEscapeError`) after a write |
| `notNull Violation: <M>.<f> cannot be null` | Not-null validation |
| `Validation error`, `SQLITE_CONSTRAINT: FOREIGN KEY constraint failed` | Constraint failures (§3.2) |
| `cannot store <v> in a <ty> column` | `to_db_value` |
| `the transaction has already finished` | Use after commit / rollback |

### 17.3 CSV codes

`CSV_UNSUPPORTED`, `CSV_TOO_LARGE`, `CSV_TOO_MANY_ROWS`,
`CSV_TOO_MANY_FILES`, `CSV_HEADER`, `CSV_PARSE`, `CSV_ROW_INVALID`,
`CSV_ROW_FAILED` (a row's write failed; `cause_code` keeps the write error's
`extensions.code`), `CSV_ROW_NO_MATCH`. Row numbers are 1-based, the header
excluded.

---

## 18. Concurrency and invariants

- **Send + Sync.** `Connection`, `Transaction`, `DynEntity`, `Permission`,
  `MutationPlugin`, `CacheStore`, `KeyTranslator`, `CsvRows` and every
  closure type are `Send + Sync`; adapter futures are `Send`.
- **No lock across `.await`.** `clippy::await_holding_lock` is denied.
  `std::sync::Mutex` guards (cache state, batches, `ScopeCx::after_commit` /
  `trace`) are released before any await; poisoned locks are recovered
  (`into_inner`) rather than panicking. SeaORM and `diesel-async`
  transactions use Tokio async locks (`RwLock` / `Mutex`).
- **Atomic entries.** Each mutation entry, each CSV upload and each import
  is one transaction (or savepoint); a failure rolls back exactly that unit.
- **Scope is re-checked.** Every root create / update / restore and every
  link that moves a key is re-counted under the scope after the write and
  rolled back if it escaped (§12.4).
- **Only written rows are reported.** A row the database refused to update,
  delete or restore (0 affected rows) is left out, like a row outside the
  scope (§9.8).
- **Claimed writes have one path.** A claimed model is written by ormize only
  under `ScopeCx::direct` (§13); CSV to it goes to the plugin or is refused.
- **Deterministic shape.** Fields, associations and models keep definition
  order (`IndexMap`), which fixes the projection's field order.
- **Cache safety.** Reads inside a transaction are never cached unless the
  transaction is a read-only RLS wrap; RLS reads key on the reader's
  identity; writes bump every tag they can reach.
- **RLS values are bound.** Settings are passed as parameters and roles are
  validated and quoted; nothing is session-scoped.

---

## 19. Differences from TS ormize and unsupported features

| TS ormize / gqlize | ormize-rs |
| --- | --- |
| Sequelize models and the Sequelize adapter | sea-query statements over SeaORM or Diesel adapters; Sequelize's naming, ordering, operator and error semantics reproduced where they are visible |
| Closures inside the definition (methods, hooks, `before` / `after`, operators, overrides) | Declarations stay in `Definition`; implementations live on `Model::methods` (§10) |
| Global ids decoded inside ormize | Raw keys; the projection supplies a `KeyTranslator` (§9.1) |
| One write path | A `MutationPlugin` can take over claimed models' writes (§13); not in TS ormize |
| `syncRowSecurity` against a live database | Not ported; `generate_rls_sql` prints the idempotent script (§16.3) |
| `belongsToMany` hops in RLS policies | Not supported (§16.2) |
| `belongsToMany` via SeaORM `belongs_to` / `has_*` helpers | Use `belongs_to_many::<J>`; a `BelongsToMany` kind in the plain relationship list fails (`belongsToMany is not supported yet`) |
| Sequelize pluralization | Common English rules only; set `tableName` when sharing a database with a gqlize deployment |
| Composite keys in relationships | Single-column keys only (SeaORM description refuses others) |
| Eager `belongsToMany` includes | Not JOINed by `list_eager` |
| Range / array / regexp operators | Postgres only, as in Sequelize (§7.2) |
| Sequelize `GEOMETRY` on any dialect with geometry support; filtered with Sequelize operators | PostGIS on Postgres only; GeoJSON in and out; only null checks and `withinDistance` filter it, and it cannot be sorted (§6.1) |
| A role rule's `any` drops its branches' `set`s, so an `any` of `own` / `tenant` branches creates unscoped | The first forcing branch's values are forced and the row is re-checked against the OR (§11.2) |
| `add` on a belongsTo / hasOne is not in the schema (and has no accessor to run) | Refused with an error (§9.6); a filter-form `remove` on one is refused too |
| (not in gqlize) Flattened 1:1 extension side tables in other schemas (`<ext>.<field>`, per request) | Implemented (§5.7, [`docs/design/extension-side-tables.md`](design/extension-side-tables.md)); per-request inclusion is `Permission::side` plus `ListQuery::sides`, not new `Writer` / `ScopeCx` fields |
| (not in gqlize) `time` / `jiff` instead of `chrono` | Dates are `time` values (§6.2); chrono is the default feature `chrono`, for chrono entities and values. `jiff` is not supported: SeaORM 2.0 has no `with-jiff`. |

### 19.1 Notes on the code as it stands

No known defects are recorded. Behaviour that differs from TS ormize on
purpose is in the table above.

---

## 20. Tests and conformance

| Location | Covers |
| --- | --- |
| `tests/rls.rs` + `tests/rls/` | RLS conformance. Every fixture in `tests/rls/fixtures` (`compile`, `declared`, `errors`, `hops`, `runtime`) is run through the port and compared **byte for byte** with `tests/rls/golden`, written by the real gqlize via `tests/rls/harness.ts` and `tests/rls/regen.sh` (gqlize commit `1da633259e3f403a2247b7223a98fb773c061ac0`, run in a `node:24-bookworm` container). Tests: `declared_policies`, `compiled_role_rules`, `hop_functions`, `errors_and_edge_cases`, `transaction_runtime`. Goldens are never edited by hand: add a fixture and regenerate. |
| `tests/adapters.rs` | One scenario (creates with nested creates, nested creates into `NOT NULL` foreign keys (hasMany and hasOne under a create and an update, a belongsTo create, a belongsToMany create; the stored keys checked; a child failing its own validation rolling the entry back), a failing entry rolling back as a whole, filters / ordering / paging, an eager find, update and delete, savepoints, a dropped transaction rolling back) run through each adapter on SQLite; with both adapters on, they must agree row for row. With `ORMIZE_PG_A`/`_B` or `ORMIZE_MYSQL_A`/`_B` (two empty databases each) the same comparison runs on Postgres / MySQL, skipped otherwise. Also: a Diesel `table!` as a model, a SeaORM entity model on its own adapter (pool and transactions), and that a SeaORM entity model fails cleanly on another adapter. |
| `tests/plugin.rs` | A claimed model's `mutate` goes to the plugin (nothing written, context passed, `MutationArgs` survive a JSON round trip); an unclaimed model is written; a `direct` scope writes the claimed model; CSV uploads to a claimed model go to `MutationPlugin::csv` (with their `apply`), or are refused by the default and write nothing. |
| `tests/writes.rs` | `RoleBased` `any` on create (the forced value and the OR, a forged value refused, a create never unscoped); the create re-check catching a hook that moves a forced value (for `own` and `any`); transforms from `MutationArgs::apply` only, on create and update; `write_import` returning `after`'s rows; `add` refused on belongsTo / hasOne, `remove` taking `true` / `false` only, `set` linking; writes the database refuses (SQLite `RAISE(IGNORE)` triggers standing in for row-level security) left out of update, soft and hard delete and restore results, a refused belongsTo link keeping the parent's key, a refused CSV update row `CSV_ROW_NO_MATCH`; nested hasMany / hasOne creates written with the parent's key (their validate and create hooks see it, a hook that moves it is moved back, under an update too), a belongsTo create writing its source on the new target, and an empty belongsTo create leaving a `NOT NULL` key refused with nothing stored. |
| `tests/geometry.rs` | PostGIS columns (§6.1): bad declarations refused, the DDL type, other backends refused (registry, DDL, reads and writes on SQLite), a SeaORM entity's `Custom` column type. With `ORMIZE_PG_A` (a Postgres with PostGIS available; the test creates the extension) one scenario: creates (object, text and null GeoJSON; nested), the exact GeoJSON returned, the SRID stored, `withinDistance`, null checks, equality and ordering refused, an eager find's JOINed geometry, update, a non-GeoJSON value refused; and a SeaORM entity's geometry column. With `ORMIZE_PG_B` as well (feature `diesel`), Diesel runs the scenario too and must agree. |
| `tests/side_tables.rs` | Side tables (§5.7): an owner and two sides in three Postgres schemas (unqualified tables on SQLite). Creates (nested), flat reads with `null` for a missing side row, filters, quantifiers (`some` / `none` / `every` / `is`), `Required`, sorts, keyset pages, counts and join counts, eager finds (root and include sides); updates and upserts, the owner's version raised by a side-only change and the side's version column, stale refused, soft delete and restore stamping a side, hard delete removing a side row, write hooks once per record with flat rows; exclusion (`Permission::side`, `ListQuery::sides`: absent fields, `SIDE_NOT_INCLUDED` for filters, sorts, cursors, quantifiers, includes, write inputs and filters); CSV headers and a CSV update; the read cache; cache tags; RLS SQL; DDL; declaration checks; a SeaORM entity and a Diesel `table!` with a side. SQLite always; Postgres with `ORMIZE_PG_A` (SeaORM) and `ORMIZE_PG_B` (Diesel). |
| `tests/replicas.rs` | `ReadReplicas` over two SQLite files that do not replicate: writes land on the primary, a read outside a transaction is answered by the replica, reads and writes inside a transaction run on the primary, and with no replicas everything reads the primary. |
| `tests/common/` | A SQLite file through whichever adapter is compiled in (SeaORM, else Diesel) and the registry's tables, so `plugin`, `writes` and `replicas` run under every feature set. |
| Unit tests in `src/` | `adapter::replicas` (`is_read`), `cache` (concurrent reads share one fetch; invalidation), `csv` (`write_csv` quoting), `csv::read` (csv-parse behaviour),
`csv::header` (header paths, cell readers), `geometry` (declarations, statements, key order, backend refusal), `model` (default key names, pluralization), `permission` (`deepmerge`, role gates, scope sugar). |

Query behaviour beyond these (filters, reads, writes, scopes, hooks, CSV
end to end) is covered by gqlize-rs's conformance suite, which pins this
crate by `rev`; AGENTS.md requires running it against a path dependency
before that pin moves.

Commands (README, AGENTS.md):

```sh
cargo test                                   # SeaORM, SQLite
cargo test --features diesel                 # both adapters, and that they agree
cargo test --no-default-features --features diesel,sqlite   # Diesel alone
cargo check --no-default-features --features diesel,sqlite
cargo clippy --all-targets --all-features -- -D warnings
GQLIZE_SRC=/path/to/gqlize tests/rls/regen.sh tests/rls/fixtures/<name>.json
```
