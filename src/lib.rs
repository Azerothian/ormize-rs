//! # ormize
//!
//! A Rust port of [gqlize](https://github.com/Azerothian/gqlize)'s ormize:
//! the GraphQL-free model layer, over a pluggable database adapter.
//!
//! - [`adapter`]: where statements run. [SeaORM](https://www.sea-ql.org/SeaORM/)
//!   (feature `sea-orm`, default) or [Diesel](https://diesel.rs/) (feature
//!   `diesel`); every statement is built with sea-query. Behind a Postgres
//!   pooler in transaction mode (PgBouncer, Supavisor), see
//!   [`adapter::pooling`].
//! - [`entity`]: the type-erased operations the engine runs, and SeaORM
//!   entities described as gqlize models (Rust-first).
//! - [`table`]: a model run from its metadata alone, on any adapter
//!   (gqlize `Definition`s, Diesel tables).
//! - [`definition`]: gqlize's `Definition` format (serde), for definitions
//!   kept as data and for the conformance fixtures.
//! - [`model`]: the resolved registry every projection is built from.
//! - [`filter`]: portable `where` trees → sea-query conditions.
//! - [`convert`]: column types and values ↔ gqlize types and JSON.
//! - [`geometry`]: PostGIS geometry columns as GeoJSON (Postgres only).
//! - [`hook`]: async write hooks that run inside the write's transaction.
//! - [`rls`]: Postgres row-level security policies, their DDL, and the
//!   per-transaction settings.
//!
//! Projections ([gqlize](https://github.com/Azerothian/gqlize-rs) for GraphQL) sit on top and own their wire
//! concerns: global ids, cursors, the schema.

pub mod adapter;
pub mod cache;
pub mod convert;
pub mod csv;
pub mod dates;
pub mod definition;
pub mod entity;
pub mod extend;
pub mod filter;
pub mod geometry;
pub mod hook;
pub mod model;
pub mod permission;
pub mod plugin;
pub mod read;
pub mod rls;
pub mod scope;
pub mod side;
pub mod table;
pub mod write;

pub use definition::Definition;
#[cfg(feature = "sea-orm")]
pub use entity::{model as describe, Models};
pub use extend::{ColumnExt, ExtendedEntity, ModelExtension, ModelExtensions};
pub use model::{DefinitionError, Registry};
pub use permission::FORBIDDEN_FIELD;

/// [`OrmError::code`] of a write refused because its row moved on since it
/// was read, or is not at the version the caller named (optimistic locking,
/// `options.version`). Its extensions carry `model`, `key` (the primary key
/// value), `version` (the row's version now) and `expected`.
pub const STALE: &str = "STALE";

/// [`OrmError::code`] of a filter, sort, keyset cursor or write input that
/// names a field of a side table ([`side`]) the request does not include
/// ([`permission::Permission::side`], [`read::ListQuery::sides`]): refused,
/// never silently dropped. Its extensions carry `model`, `side` and `field`.
pub const SIDE_NOT_INCLUDED: &str = "SIDE_NOT_INCLUDED";

/// An error from the model layer: a message, as gqlize/ormize report them,
/// and optional structured details (gqlize's GraphQL `extensions`).
#[derive(Debug, Clone, PartialEq)]
pub struct OrmError {
    pub message: String,
    pub extensions: Option<serde_json::Map<String, serde_json::Value>>,
}

impl OrmError {
    pub fn msg(m: impl Into<String>) -> Self {
        OrmError {
            message: m.into(),
            extensions: None,
        }
    }

    pub fn with_extensions(
        m: impl Into<String>,
        ext: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        OrmError {
            message: m.into(),
            extensions: Some(ext),
        }
    }

    /// The error's `code` extension ([`STALE`], ...), when it has one.
    pub fn code(&self) -> Option<&str> {
        self.extensions.as_ref()?.get("code")?.as_str()
    }
}

impl std::fmt::Display for OrmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OrmError {}

/// A JSON number the way `JSON.stringify` writes it: integral values without a
/// fraction.
pub fn js_number(n: f64) -> serde_json::Value {
    if n == n.trunc() && n.abs() < 9.007_199_254_740_992e15 {
        serde_json::Value::Number(serde_json::Number::from(n as i64))
    } else {
        serde_json::Number::from_f64(n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null)
    }
}
