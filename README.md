# ormize-rs

A Rust port of [gqlize](https://github.com/Azerothian/gqlize)'s ormize: the
GraphQL-free model layer, over [SeaORM](https://www.sea-ql.org/SeaORM/).

- **Models.** Rust-first SeaORM entities described as gqlize models
  (`describe::<Entity>("Name")`, `Models` builder), or gqlize `Definition`s
  kept as data. Associations (`belongsTo`, `hasOne`, `hasMany`,
  `belongsToMany`), soft delete, hooks (model and global), methods.
- **Reads and writes.** Portable `where` trees, ordering, paging, counts,
  includes, and gqlize's relationship verbs on create / update / delete, all
  as SeaORM queries. SQLite, Postgres and MySQL.
- **Permissions and scopes.** Role-based permissions and row scopes, checked
  in Rust; **Postgres row-level security** policies, their DDL
  (`rls::generate_rls_sql`) and per-transaction settings.
- **CSV.** csv-parse-compatible reading, header paths, uploads in one
  transaction, multi-file imports with `@ref` tokens.
- **Read cache.** Pluggable store (`MemoryCacheStore` LRU), TTL, request
  merging, per-model invalidation tags.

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
cargo test                       # SQLite
cargo test --features postgres,mysql
cargo clippy --all-targets --all-features -- -D warnings
GQLIZE_SRC=/path/to/gqlize tests/rls/regen.sh tests/rls/fixtures/<name>.json
```
