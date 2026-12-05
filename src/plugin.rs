//! Plugins a host registers on [`crate::Models`] and every engine over the
//! registry (gqlize, temporalize) honours.
//!
//! - [`MutationPlugin`]: takes over the writes of the models it claims. A
//!   host uses it to run mutations elsewhere, for example as durable
//!   workflows: the plugin hands the call off and returns the rows the
//!   executor wrote. The executor runs the same [`crate::write::Writer`] with
//!   [`crate::scope::ScopeCx::direct`] set, so its writes go to the database
//!   instead of back to the plugin. CSV uploads go to [`MutationPlugin::csv`]
//!   (refused unless the plugin runs them); a multi-model CSV import touching
//!   a claimed model is refused (its cross-file references cannot be handed
//!   off).
//!
//! Permissions are a plugin too: [`crate::permission::Permission`] is the
//! interface a host implements (a role-based bag, or an external
//! authorization service).

use std::sync::Arc;

use serde_json::{Map, Value};

use crate::adapter::BoxFut;
use crate::csv::upload::{CsvOperation, RowArgs};
use crate::read::Row;
use crate::write::MutationArgs;
use crate::OrmError;

/// One mutation a [`MutationPlugin`] takes over.
#[derive(Debug, Clone)]
pub struct MutationCall {
    pub model: String,
    pub args: MutationArgs,
    /// The request context (the caller, as `permission.scope` sees it).
    pub context: Value,
}

/// One CSV upload's writes a [`MutationPlugin`] takes over: the planned
/// rows (1-based row numbers, each row's `input` / `where`), written in one
/// transaction by the executor (`Writer::write_csv`, which also reports a
/// row that matches nothing).
#[derive(Debug, Clone)]
pub struct CsvCall {
    pub model: String,
    pub op: CsvOperation,
    pub rows: Vec<(usize, RowArgs)>,
    /// The upload's transforms (`CsvRequest::apply`), for the executor to
    /// pass back to `Writer::write_csv`.
    pub apply: Option<Map<String, Value>>,
    pub context: Value,
}

/// Takes over the writes of the models it claims.
pub trait MutationPlugin: Send + Sync {
    /// Whether this plugin runs writes to `model` (else the writer writes).
    fn claims(&self, model: &str) -> bool;

    /// Run `call` and return the rows written (what the writer would have
    /// returned). An error fails the mutation.
    fn mutate(&self, call: MutationCall) -> BoxFut<'static, Result<Vec<Row>, OrmError>>;

    /// Run a CSV upload's writes. By default the upload is refused: a
    /// claimed model's writes never bypass the plugin.
    fn csv(&self, call: CsvCall) -> BoxFut<'static, Result<Vec<Row>, OrmError>> {
        Box::pin(async move {
            Err(OrmError::msg(format!(
                "CSV uploads to {} are not supported: its writes run elsewhere",
                call.model
            )))
        })
    }
}

/// The registry's plugins.
#[derive(Clone, Default)]
pub struct Plugins {
    pub mutation: Option<Arc<dyn MutationPlugin>>,
}

impl std::fmt::Debug for Plugins {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plugins")
            .field("mutation", &self.mutation.is_some())
            .finish()
    }
}
