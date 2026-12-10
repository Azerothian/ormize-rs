# Design: flattened 1:1 extension side tables

Status: **implemented** (`ormize::side`; specification §5.7). It builds on
what items 1–6 add (per-model schemas, transactional write hooks, versions,
multi-column soft delete, keyset paging, refusing denied fields) and on
`ormize::extend` (the merged `model-extensions` work).

**Deviation: per-request inclusion.** §4 and §9 below wanted new fields on
`Writer` / `ScopeCx` (after giving them constructors). gqlize-rs builds
`Writer`, `ScopeCx`, `Required`, `JoinCount` and `MutationArgs` with
exhaustive struct literals, so none of them grew. Instead a side is
included when the request's permission allows it:
`Permission::side(model, side)` (default `true`). Reads ask
`Reader::permission` (a writer's own reads ask `Reader::side_gate`, which it
sets from the scope's permission), writes ask `ScopeCx::permission`, and no
permission includes every side. `ListQuery::sides` (additive: gqlize-rs
builds `ListQuery` with `..Default::default()` / `..q.clone()`) narrows a
read further. §9's constructors are not needed for this and were not done.

Other choices made while implementing:

- A read joins each side as a subquery whose columns are renamed
  `<side>.<column>` (so the owner's bare column references stay
  unambiguous); `Model::column_ref` names a side column
  `"<side>"."<side>.<column>"`. Outside a joined top-level statement
  (quantifier and `Required` subqueries, include `ON`s) a side field reads a
  correlated scalar subquery instead.
- A side's `version` column holds the owner's version (so a side
  `version` needs a versioned owner).
- Hard delete deletes the owner's row first, then the side rows (the FK
  also cascades): deleting the sides first would lose them when the
  database refuses the owner's delete.
- An owner RLS policy on a side field uses `EXISTS`: a record without a
  side row fails it.

## 1. What is wanted

manageware/core keeps one **side table** per plugin that extends a model,
in the extending plugin's schema, keyed 1:1 on the owner's primary key:

```text
billing.invoice                    owner's table   (o_<org>.<model> for an org's own model)
reports.billing__invoice__ext      side table      (id = billing.invoice.id)
crm.billing__invoice__ext          another side table
```

A record is **flat**: the side's fields are named `<ext>.<field>`
(`reports.category`) next to the owner's, in reads, writes, filters, sorts
and soft deletes. Which sides exist for a request is **per organisation**:
a side whose plugin the organisation has not enabled is not read, not
written, and its fields cannot be named.

Modelling a side as a `hasOne` would change the shape (a nested object on
the wire, `{reports: {is: {...}}}` in filters) and still not give
per-request inclusion. `ModelExtensions::column` adds columns to the
owner's **own** table, which is a different thing: the side lives in
another schema, is owned by another plugin, and is created and dropped
with it.

## 2. How it compares with `ModelExtensions`

| | `ModelExtension::column` (today) | Side table (this design) |
| --- | --- | --- |
| Storage | a column on the owner's table | a row in another table, same key |
| Schema | the owner's | the extender's (`Model::schema`, item 1) |
| Field names | `field` | `ext.field` |
| Present | always | per request (enabled sides) |
| DDL | `ALTER TABLE ... ADD COLUMN` | `CREATE TABLE` of its own |

The design reuses `ModelExtensions` as the place a plugin declares what
it adds: `ModelExtension::side_table(SideTable)` next to `column`,
`belongs_to`, `write_hook`.

## 3. Model

```rust
/// One side table of a model (`Model::sides`).
pub struct SideTable {
    /// The prefix of its fields: `reports` in `reports.category`.
    pub name: String,
    pub schema: Option<String>,
    pub table: String,
    /// The side's column holding the owner's key (default: the owner's
    /// primary key column name).
    pub key: String,
    /// Its fields, by their own name (`category`), as `FieldMeta`s.
    pub fields: IndexMap<String, FieldMeta>,
    /// Soft-delete columns the side shares with its owner (`deletedAt`,
    /// `options.softDelete`), stamped and cleared with the owner's.
    pub soft_delete: bool,
    /// A version column, raised with the owner's (core keeps one).
    pub version: Option<String>,
}
```

- `Model::sides: IndexMap<String, SideTable>` (new field, **after** the
  gqlize-rs coordination in §9).
- `FieldMeta` gains `side: Option<String>`: a flattened field
  `reports.category` is in `Model::fields` under that name with
  `side: Some("reports")` and `column: "category"`. This is the point of
  the design: everything that resolves fields through `Model::field`
  (filters, order, keyset, `to_fields` / `to_columns`, `process_inputs`,
  gates) sees side fields as fields, and only the places that turn a
  field into a **column reference** need to know where it lives.
- `Model::column_ref(field) -> ColumnName`: the owner's
  `schema.table.column`, or the side's alias `"reports"."category"`.
  Every column reference in `filter.rs`, `read.rs`, `table.rs` and
  `rls/compile.rs` goes through it (they already go through
  `Model::column_name` after item 1, so this is one more indirection).
- Definitions: `options.sides` (serde) mirrors `SideTable`, for
  definitions kept as data; `ModelExtension::side_table` for plugins.

## 4. Per-request inclusion

A request names the sides it includes; nothing else is read or written.

- **Reads:** `ListQuery::sides: Option<Vec<String>>`: `None` is every
  side (the default keeps a registry without per-org enablement simple),
  `Some(list)` only those. `ListQuery` is built with `..Default::default()`
  by gqlize-rs, so the field is additive.
- **Writes:** the `Writer` cannot take a new field (§9). The included
  sides travel on the hook/scope context instead: `ScopeCx` cannot grow
  either, so the first step is §9's constructors; then
  `ScopeCx::sides: Option<Vec<String>>`, read by the writer.
- **Naming an excluded side's field** in a filter, sort, cursor or input
  is refused with a new code, `SIDE_NOT_INCLUDED` (its extensions name the
  side and field), exactly as item 6 refuses a denied field: never
  silently dropped. An excluded side's fields are absent from rows (not
  `null`, which would read as "empty").

## 5. Reads

`TableEntity` (and `ExtendedEntity`) gain the sides. A find with sides
`S` is:

```sql
SELECT o.*, "reports"."category" AS "reports.category", ...
FROM "billing"."invoice"
LEFT JOIN "reports"."billing__invoice__ext" AS "reports"
       ON "reports"."id" = "billing"."invoice"."id"
WHERE <condition over owner and side columns>
ORDER BY <owner or side columns>, <key>
```

- LEFT JOIN: a record without a side row reads its side fields as `null`
  (a side row is created on the first write that gives one of its fields).
- The condition is built against `Model::column_ref`, so `{"reports.category":
  {"eq": "x"}}` compiles to `"reports"."category" = $1`, and quantifiers,
  keyset cursors (item 5) and denied-field checks (item 6) need no change.
- `count` joins only the sides its condition names.
- Eager finds (`list_eager`) join the root's sides inside the root
  subquery (they are root columns); includes get their target's included
  sides joined under `path.ext` aliases.
- A side with soft-delete columns is filtered by the owner's
  `deletedAt` only: the side is stamped with the owner, never on its own.
- SeaORM-entity models: a model with sides runs through `TableEntity`
  (as a geometry model already does), keeping `register_schema`.

## 6. Writes

All inside the entry's transaction, as one record:

- **Routing.** `process_inputs` keeps side fields (they are fields);
  `to_columns` splits values by `FieldMeta::side` into the owner's and one
  map per included side.
- **Create.** Insert the owner (its key comes back), then one `INSERT`
  per included side that has a value, with the owner's key. A side with
  `NOT NULL` columns and no value is the app's problem: its declaration
  should give a default.
- **Update.** The owner's `UPDATE` (only if it changed), then per side with
  a changed field an **upsert** (`INSERT ... ON CONFLICT (key) DO UPDATE`
  on Postgres and SQLite, `ON DUPLICATE KEY UPDATE` on MySQL; sea-query's
  `OnConflict`). Only fields that changed are written (D5), so a side not
  touched is not written.
- **Version (item 3).** The record's version is the owner's: the owner's
  CAS row update runs even when only a side field changed (it raises the
  version; that is what makes the change visible to a concurrent writer).
  A side's own `version` column, when declared, is raised with it.
- **Soft delete and restore (item 4).** The owner's `UPDATE` stamps
  `deletedAt` + `options.softDelete`; then every side row (included or
  not: a delete is of the record) with `soft_delete: true` gets the same
  values (`$uuid`'s deletion id shared). Restore clears them the same way.
  Hard delete deletes the side rows first (or relies on an FK `ON DELETE
  CASCADE`, which the DDL declares).
- **Hooks (item 2).** One `BeforeWrite` / `AfterWrite` per **record**, not
  per table: `values` and `after` are flat (side fields as `ext.field`), so
  an audit or revision hook sees the whole record, as core's do.
- **Unique-on-restore** (core refuses a restore whose unique value was
  taken since): out of scope; a database unique index does it.

## 7. Everything else

- **Gates (item 6):** a side field is gated as `field(model, "ext.field")`;
  a side can be gated whole with `relationship(model, "ext", ...)`-style
  key, or a new `Permission::side(model, ext)` (default allow).
- **CSV:** headers `ext.field` route like inputs; the header-path parser
  treats `.` as a relationship separator today, so a side prefix must win
  over a relationship of the same name (refuse the clash at registry
  build).
- **Read cache:** reads tag the side tables they join (`side:<schema>.<table>`);
  writes to a model invalidate its sides' tags.
- **RLS:** `generate_rls_sql` treats a side table like a model table: its
  own `options.rls` policies, `"schema"."table"` qualification (item 1).
  A policy on the owner that names `ext.field` compiles to a correlated
  `EXISTS` on the side (the policy runs per table, it cannot JOIN).
- **DDL:** `SideTable::create_table()` (key column = owner's key type,
  primary key, FK to the owner `ON DELETE CASCADE`, the soft-delete and
  version columns). Core keeps its own `apply_schema`; this is for apps and
  tests.

## 8. Phases (each its own PR)

1. `FieldMeta::side`, `Model::sides`, `Model::column_ref`; reads with all
   sides (`ListQuery::sides = None`) on `TableEntity`: filters, sorts,
   keyset, counts. Tests: owner + two sides in three schemas on Postgres
   (both adapters), SQLite with attached databases.
2. Writes: create / update (upsert) routing, version, hooks with flat
   rows.
3. Soft delete / restore / hard delete across sides.
4. Per-request inclusion: `ListQuery::sides`, `SIDE_NOT_INCLUDED`, and the
   writer's side list (after §9).
5. Eager finds, CSV, cache tags, RLS, DDL.

Rough size: 1.5–2.5k lines with tests, most of it in `table.rs`,
`write.rs` and the tests.

## 9. Prerequisite: gqlize-rs builds `Writer`, `ScopeCx`, `Required` by hand

gqlize-rs constructs `ormize::write::Writer`, `ormize::scope::ScopeCx` and
`ormize::read::Required` with exhaustive struct literals, so none of them
can gain a field without breaking it (item 6 had to drop a
`Required::scope_where` for this reason). Before phase 4:

- add `Writer::new(registry, conn, keys)` with builder setters, and
  `Default`-friendly construction for `ScopeCx` (it already has
  `ScopeCx::new`) and `Required` (already `Default`);
- move gqlize-rs to them (`..Default::default()` / constructors), run its
  conformance suite against the path dependency, move its pin;
- then mark the structs `#[non_exhaustive]` so the next field is additive.

## 10. `chrono` → `time`: done after this note

First left out of this stack as not cheap; since done on its own branch
(`ormize/time`, stacked on this one). Dates are `time` values throughout
(`ormize::dates`, specification §6.2). chrono stays, as the opt-in feature
`chrono`, for SeaORM entities with chrono fields (gqlize-rs's tests have
one, so it enables `features = ["chrono"]`); the default build has no chrono
in ormize's dependency graph, so core's `deny.toml` needs no `ormize` entry
in its `chrono` wrappers list. `jiff` is not offered: SeaORM 2.0 has
`with-time` but no `with-jiff`, so `time` is the one type both adapters
share.
