//! Models' runtime side: the type-erased operations ([`DynEntity`]) every
//! read and write goes through.
//!
//! A model gets its operations from one of:
//!
//! - a SeaORM entity described with [`model`] (feature `sea-orm`): the
//!   entity's own query API, on the SeaORM adapter;
//! - its metadata alone ([`crate::table::TableEntity`]): sea-query statements
//!   on any adapter. Models from gqlize `Definition`s and Diesel tables run
//!   this way ([`crate::Registry::attach_tables`]).

use std::sync::Arc;

use sea_query::{Alias, Condition, Expr, IntoCondition, TableCreateStatement};
use serde_json::{Map, Value};

pub use crate::adapter::{Backend, BoxFut, Db};
use crate::OrmError;

#[cfg(feature = "sea-orm")]
mod seaorm;
#[cfg(feature = "sea-orm")]
pub use seaorm::*;

/// A read: filter, order, page.
#[derive(Debug, Clone)]
pub struct Find {
    pub condition: Condition,
    /// `(column, descending)` pairs.
    pub order: Vec<(String, bool)>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    /// The side tables ([`crate::side`]) read with the rows: `None` is every
    /// side, `Some(list)` only those. A side read comes back as its
    /// `<side>.<column>` columns; one not read is absent.
    pub sides: Option<Vec<String>>,
    /// Sides the condition names (joined under their names, read or not).
    pub joins: Vec<String>,
}

impl Default for Find {
    fn default() -> Self {
        Find {
            condition: Condition::all(),
            order: Vec::new(),
            limit: None,
            offset: None,
            sides: None,
            joins: Vec::new(),
        }
    }
}

/// One entity's operations, type-erased so the engine can serve every
/// registered entity through one interface. Rows are JSON maps keyed by
/// **column** name.
pub trait DynEntity: Send + Sync {
    fn table(&self) -> &str;
    fn find<'a>(
        &'a self,
        db: Db<'a>,
        q: Find,
    ) -> BoxFut<'a, Result<Vec<Map<String, Value>>, OrmError>>;
    fn count<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>>;
    /// [`Self::count`] with the side tables ([`crate::side`]) the condition
    /// names joined under their names.
    fn count_sides<'a>(
        &'a self,
        db: Db<'a>,
        condition: Condition,
        sides: Vec<String>,
    ) -> BoxFut<'a, Result<u64, OrmError>> {
        if sides.is_empty() {
            return self.count(db, condition);
        }
        // an entity that does not join side tables cannot count over them
        Box::pin(async move {
            Err(OrmError::msg(format!(
                "this entity cannot count with side tables joined ({})",
                sides.join(", ")
            )))
        })
    }
    /// The table's columns and the types to decode them as (a raw result,
    /// such as an eager find's JOIN, is decoded with them).
    fn columns(&self) -> Vec<crate::adapter::ColumnSpec>;
    /// Insert one row from column values; returns the inserted row.
    fn insert<'a>(
        &'a self,
        db: Db<'a>,
        values: Map<String, Value>,
    ) -> BoxFut<'a, Result<Map<String, Value>, OrmError>>;
    /// `UPDATE ... SET <values> WHERE <condition>`; returns rows affected.
    fn update<'a>(
        &'a self,
        db: Db<'a>,
        values: Map<String, Value>,
        condition: Condition,
    ) -> BoxFut<'a, Result<u64, OrmError>>;
    /// `DELETE ... WHERE <condition>`; returns rows affected.
    fn delete<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>>;
    /// Register the entity's table on a SeaORM schema builder (a no-op for
    /// entities SeaORM does not know).
    #[cfg(feature = "sea-orm")]
    fn register_schema(&self, builder: sea_orm::SchemaBuilder) -> sea_orm::SchemaBuilder {
        builder
    }
    /// The `CREATE TABLE` statement for `backend` (tests, quick starts).
    fn create_table(&self, backend: Backend) -> TableCreateStatement;
    /// [`Self::create_table`], refused when the table cannot live on
    /// `backend` (a PostGIS geometry column anywhere but Postgres).
    fn try_create_table(&self, backend: Backend) -> Result<TableCreateStatement, OrmError> {
        let t = self.create_table(backend);
        crate::geometry::check_create(&t, backend)?;
        Ok(t)
    }
}

/// A column reference for conditions and ordering.
pub fn col(name: &str) -> Expr {
    Expr::col(Alias::new(name))
}

/// Conditions are plain sea-query conditions over column names.
pub fn cond(e: impl IntoCondition) -> Condition {
    e.into_condition()
}

/// A shareable handle to an entity's operations.
#[derive(Clone)]
pub struct EntityHandle(pub Arc<dyn DynEntity>);

impl std::fmt::Debug for EntityHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EntityHandle({})", self.0.table())
    }
}

/// `item_id` → `itemId`; already camelCase names are kept.
pub fn camel_case(s: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for (i, ch) in s.chars().enumerate() {
        if ch == '_' {
            upper = i > 0;
            continue;
        }
        if upper {
            out.extend(ch.to_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    out
}
