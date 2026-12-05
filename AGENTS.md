# AGENTS.md

`ormize`: the GraphQL-free half of the gqlize port. See README.md.

- Statements are built with sea-query and run through `adapter::Connection`.
  Nothing outside `src/adapter/` and `src/entity/seaorm.rs` may name a
  SeaORM or Diesel type; `tests/adapters.rs` keeps the two adapters agreeing
  row for row (SQLite always, Postgres / MySQL with `ORMIZE_PG_*` /
  `ORMIZE_MYSQL_*` on throwaway databases of your own).
- No GraphQL, HTTP or sandwich here. Anything about the wire (global ids,
  cursors, the schema) belongs in gqlize-rs; serving belongs in parton-rs.
- Never hold a `std::sync::Mutex` guard across `.await`
  (`clippy::await_holding_lock` is denied).
- The RLS goldens in `tests/rls/golden` are made by the real gqlize
  (`tests/rls/regen.sh`, pinned commit). Never edit a golden by hand; add a
  fixture and regenerate.
- gqlize-rs pins this crate by `rev`. A behaviour change here needs
  gqlize-rs's conformance suite run against it (path dependency) before the
  pin moves.
- Checks before handing back: `cargo fmt --all --check`,
  `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test`,
  `cargo test --features diesel`, and
  `cargo check --no-default-features --features diesel,sqlite`.
