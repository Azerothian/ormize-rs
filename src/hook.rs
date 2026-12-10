//! Async write hooks that run inside the write's transaction.
//!
//! A [`WriteHook`] sees every row write the [`crate::write::Writer`] makes
//! (creates, updates, soft and hard deletes, restores, and the key writes
//! relationship verbs make) on the connection the write runs on: within
//! [`crate::write::Writer::mutate`], CSV uploads and imports, that is the
//! entry's open transaction (a savepoint inside a request's RLS
//! transaction). So a hook can write audit, revision, numbering or search
//! rows that commit or roll back with the record, and an error from a hook
//! rolls the entry back.
//!
//! - [`WriteHook::before_write`] runs just before the statement, after the
//!   Sequelize-style model hooks (`beforeCreate`, `beforeSave`, ...). It may
//!   change the values about to be written.
//! - [`WriteHook::after_write`] runs just after it, with the row as the
//!   database now holds it (read back on the same connection), before
//!   `afterCreate` / `afterSave` / ....
//!
//! Hooks are registered for every model on the registry
//! ([`crate::Registry::write_hooks`]) and per model
//! ([`crate::model::Methods::write_hooks`], or
//! [`crate::ModelExtension::write_hook`]); the registry's run first, each
//! list in order.
//!
//! A write the [`crate::write::Writer`] is called for directly
//! ([`crate::write::Writer::create`], [`crate::write::Writer::update`], ...)
//! runs on the connection it is given: pass a transaction for the hooks'
//! writes to be atomic with it.

use std::sync::Arc;

use serde_json::{Map, Value};

use crate::adapter::{BoxFut, Db};
use crate::model::{Model, Registry};
use crate::read::Row;
use crate::OrmError;

/// What a write does to its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteOp {
    /// An `INSERT`.
    Create,
    /// An `UPDATE` (a root or nested update, or a relationship verb moving a
    /// key).
    Update,
    /// A delete: an `UPDATE` stamping the soft-delete columns on a paranoid
    /// model ([`BeforeWrite::soft`]), else a `DELETE`.
    Delete,
    /// An `UPDATE` clearing the soft-delete columns.
    Restore,
}

/// A write about to be made.
pub struct BeforeWrite<'a> {
    /// Where the write runs: the entry's transaction under `mutate`.
    pub db: Db<'a>,
    pub registry: &'a Registry,
    pub model: &'a Model,
    pub op: WriteOp,
    /// A delete that stamps the soft-delete columns (an `UPDATE`).
    pub soft: bool,
    /// The request context ([`crate::scope::ScopeCx::context`]).
    pub context: &'a Value,
    /// The operation's arguments ([`crate::write::Writer::args`]).
    pub args: &'a Value,
    /// The row as it is (none for a create), field-keyed.
    pub current: Option<&'a Row>,
    /// The values about to be written, field-keyed: every value of a create,
    /// the changed fields of an update, the soft-delete columns of a soft
    /// delete or restore, nothing for a hard delete. A hook may change them;
    /// keys that are not fields of the model are dropped.
    pub values: &'a mut Map<String, Value>,
}

/// A write just made.
pub struct AfterWrite<'a> {
    pub db: Db<'a>,
    pub registry: &'a Registry,
    pub model: &'a Model,
    pub op: WriteOp,
    pub soft: bool,
    pub context: &'a Value,
    pub args: &'a Value,
    /// The row before the write (none for a create).
    pub before: Option<&'a Row>,
    /// The row as the database holds it now (none after a hard delete).
    pub after: Option<&'a Row>,
}

/// Async hooks around each row write, inside its transaction.
pub trait WriteHook: Send + Sync {
    fn before_write<'a>(
        &'a self,
        write: &'a mut BeforeWrite<'_>,
    ) -> BoxFut<'a, Result<(), OrmError>> {
        let _ = write;
        Box::pin(async { Ok(()) })
    }

    fn after_write<'a>(&'a self, write: &'a AfterWrite<'_>) -> BoxFut<'a, Result<(), OrmError>> {
        let _ = write;
        Box::pin(async { Ok(()) })
    }
}

/// An ordered list of write hooks.
#[derive(Clone, Default)]
pub struct WriteHooks(pub Vec<Arc<dyn WriteHook>>);

impl WriteHooks {
    pub fn push(&mut self, hook: Arc<dyn WriteHook>) {
        self.0.push(hook);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<dyn WriteHook>> {
        self.0.iter()
    }
}

impl std::fmt::Debug for WriteHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WriteHooks({})", self.0.len())
    }
}

/// A [`WriteHook`] from a `before` closure:
/// `before_write(|w| Box::pin(async move { ...; Ok(()) }))`.
pub fn before_write<F>(f: F) -> Arc<dyn WriteHook>
where
    F: for<'a, 'b> Fn(&'a mut BeforeWrite<'b>) -> BoxFut<'a, Result<(), OrmError>>
        + Send
        + Sync
        + 'static,
{
    struct Before<F>(F);
    impl<F> WriteHook for Before<F>
    where
        F: for<'a, 'b> Fn(&'a mut BeforeWrite<'b>) -> BoxFut<'a, Result<(), OrmError>>
            + Send
            + Sync,
    {
        fn before_write<'a>(
            &'a self,
            write: &'a mut BeforeWrite<'_>,
        ) -> BoxFut<'a, Result<(), OrmError>> {
            (self.0)(write)
        }
    }
    Arc::new(Before(f))
}

/// A [`WriteHook`] from an `after` closure:
/// `after_write(|w| Box::pin(async move { ...; Ok(()) }))`.
pub fn after_write<F>(f: F) -> Arc<dyn WriteHook>
where
    F: for<'a, 'b> Fn(&'a AfterWrite<'b>) -> BoxFut<'a, Result<(), OrmError>>
        + Send
        + Sync
        + 'static,
{
    struct After<F>(F);
    impl<F> WriteHook for After<F>
    where
        F: for<'a, 'b> Fn(&'a AfterWrite<'b>) -> BoxFut<'a, Result<(), OrmError>> + Send + Sync,
    {
        fn after_write<'a>(
            &'a self,
            write: &'a AfterWrite<'_>,
        ) -> BoxFut<'a, Result<(), OrmError>> {
            (self.0)(write)
        }
    }
    Arc::new(After(f))
}

/// The hooks a write on `model` runs: the registry's, then the model's.
pub(crate) fn hooks_for<'a>(
    registry: &'a Registry,
    model: &'a Model,
) -> impl Iterator<Item = &'a Arc<dyn WriteHook>> {
    registry
        .write_hooks
        .iter()
        .chain(model.methods.write_hooks.iter())
}

/// Whether any write hook applies to `model`.
pub(crate) fn any(registry: &Registry, model: &Model) -> bool {
    !registry.write_hooks.is_empty() || !model.methods.write_hooks.is_empty()
}
