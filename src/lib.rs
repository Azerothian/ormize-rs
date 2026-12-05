//! # ormize
//!
//! A Rust port of [gqlize](https://github.com/Azerothian/gqlize)'s ormize:
//! the GraphQL-free model layer over [SeaORM](https://www.sea-ql.org/SeaORM/).
//!
//! - [`entity`]: SeaORM entities described as gqlize models (Rust-first), and
//!   the type-erased operations the engine runs through SeaORM's query API.
//! - [`definition`]: gqlize's `Definition` format (serde), for definitions
//!   kept as data and for the conformance fixtures.
//! - [`model`]: the resolved registry every projection is built from.
//! - [`filter`]: portable `where` trees → SeaORM conditions.
//! - [`convert`]: SeaORM column types and values ↔ gqlize types and JSON.
//! - [`rls`]: Postgres row-level security policies, their DDL, and the
//!   per-transaction settings.
//!
//! Projections ([gqlize](https://github.com/Azerothian/gqlize-rs) for GraphQL) sit on top and own their wire
//! concerns: global ids, cursors, the schema.

pub mod cache;
pub mod convert;
pub mod csv;
pub mod definition;
pub mod entity;
pub mod filter;
pub mod model;
pub mod permission;
pub mod read;
pub mod rls;
pub mod scope;
pub mod write;

pub use definition::Definition;
pub use entity::{model as describe, Models};
pub use model::{DefinitionError, Registry};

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
}

impl std::fmt::Display for OrmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OrmError {}

impl From<sea_orm::DbErr> for OrmError {
    fn from(e: sea_orm::DbErr) -> Self {
        OrmError::msg(db_error_message(&e))
    }
}

/// A database error as Sequelize words it on SQLite (`docs/gqlize-spec`).
fn db_error_message(e: &sea_orm::DbErr) -> String {
    let raw = e.to_string();
    if raw.contains("FOREIGN KEY constraint failed") {
        "SQLITE_CONSTRAINT: FOREIGN KEY constraint failed".into()
    } else if raw.contains("UNIQUE constraint failed")
        || raw.contains("NOT NULL constraint failed")
        || raw.contains("constraint failed")
        || raw.contains("violates unique constraint")
        || raw.contains("Duplicate entry")
    {
        "Validation error".into()
    } else {
        // the database's own words, as Sequelize reports them
        database_message(e).unwrap_or(raw)
    }
}

/// The message the database itself sent, without SeaORM's wrapping.
fn database_message(e: &sea_orm::DbErr) -> Option<String> {
    let runtime = match e {
        sea_orm::DbErr::Query(r) | sea_orm::DbErr::Exec(r) | sea_orm::DbErr::Conn(r) => r,
        _ => return None,
    };
    match runtime {
        sea_orm::RuntimeErr::SqlxError(s) => s.as_database_error().map(|d| d.message().to_string()),
        _ => None,
    }
}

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
