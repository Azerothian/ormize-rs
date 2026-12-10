//! Composable extensions for any registered model.
//!
//! Any number of independent crates or modules can extend any registered model
//! (SeaORM-described, `Definition`-based, or Diesel-described) with extra
//! columns, relationships, hooks, methods, and metadata without replacing its
//! base entity:
//!
//! ```ignore
//! use ormize::definition::DataType;
//! use ormize::{ColumnExt, ModelExtensions};
//! use serde_json::json;
//!
//! let ext = ModelExtensions::new().extend("User", |m| {
//!     m.column(
//!         ColumnExt::new("is_booking_target", DataType::new("BOOLEAN"))
//!             .not_null()
//!             .default(json!(false)),
//!     )
//!     .has_many("bookings", "Booking", "userId")
//! });
//! ```
//!
//! - **Runtime operations**: models that gain columns via
//!   [`ModelExtension::column`] are upgraded to [`ExtendedEntity`], which keeps
//!   the base entity's `register_schema` (when `sea-orm` is enabled) while
//!   running reads, writes, and `CREATE TABLE` DDL via [`TableEntity`] over the
//!   merged column set (including PostGIS geometry columns).
//! - **Schema DDL**: [`ModelExtensions::alter_statements`] renders portable
//!   `ALTER TABLE ... ADD COLUMN ...` statements for Postgres, SQLite, and
//!   MySQL; [`ModelExtensions::apply_columns`] inspects the database catalog
//!   first (`PRAGMA table_info` on SQLite, `information_schema.columns` on
//!   Postgres/MySQL) so already-present columns take zero table locks and only
//!   missing columns are added.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;

use sea_query::{
    Alias, ColumnDef, ColumnType, Condition, Table, TableCreateStatement, Value as SqlValue,
};
use serde_json::{Map, Value};

use crate::adapter::{Backend, BoxFut, ColumnSpec, Connection, Db, Stmt};
use crate::convert::{column_type, to_db_value};
use crate::definition::{
    DataType, ExposedMethod, FieldDefinition, Relationship, RelationshipKind, RelationshipOptions,
};
use crate::entity::{camel_case, DynEntity, EntityHandle, Find};
use crate::model::{
    Association, DefinitionError, FieldMeta, JoinTable, MethodCall, MethodFn, Model, ModelHookFn,
    Registry, TransformCall, TransformFn,
};
use crate::table::TableEntity;
use crate::OrmError;

/// Maximum length of an unquoted PostgreSQL identifier (`NAMEDATALEN - 1`).
const MAX_IDENT_LEN: usize = 63;

/// Whether `s` is a plain lowercase SQL identifier (`[a-z_][a-z0-9_]*`,
/// length `1..=63`).
fn is_plain_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_IDENT_LEN
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !s.as_bytes()[0].is_ascii_digit()
}

/// One column added to an existing model's table.
#[derive(Debug, Clone)]
pub struct ColumnExt {
    pub column: String,
    pub field_name: Option<String>,
    pub data_type: DataType,
    pub allow_null: bool,
    pub ddl_not_null: bool,
    pub default_value: Option<Value>,
    pub unique: bool,
    pub description: Option<String>,
    pub writable: Option<bool>,
    pub deprecated: Option<String>,
}

impl ColumnExt {
    /// A nullable column with SQL name `column` (camelCase field name by
    /// default) and gqlize `data_type` (e.g. `DataType::new("STRING")`,
    /// `DataType::new("BOOLEAN")`, `DataType::new("INTEGER")`,
    /// `DataType::new("JSON")`).
    pub fn new(column: impl Into<String>, data_type: DataType) -> Self {
        ColumnExt {
            column: column.into(),
            field_name: None,
            data_type,
            allow_null: true,
            ddl_not_null: false,
            default_value: None,
            unique: false,
            description: None,
            writable: None,
            deprecated: None,
        }
    }

    /// Override the model field name (defaults to `camelCase` of the SQL
    /// column name).
    pub fn field_name(mut self, name: impl Into<String>) -> Self {
        self.field_name = Some(name.into());
        self
    }

    /// Mark the column `NOT NULL`. Combine with [`Self::default`] when adding
    /// a non-nullable column to an existing table or a model whose base writer
    /// inserts rows without knowing about this column.
    pub fn not_null(mut self) -> Self {
        self.allow_null = false;
        self.ddl_not_null = true;
        self
    }

    /// Default value for the column (marks the field auto-populated on creates
    /// and emits a SQL `DEFAULT` in `ALTER TABLE` / `CREATE TABLE`).
    pub fn default(mut self, value: Value) -> Self {
        self.default_value = Some(value);
        self
    }

    /// Add a `UNIQUE` constraint on the column.
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// Field description.
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = Some(text.into());
        self
    }

    /// Explicitly control whether clients can write this field.
    pub fn writable(mut self, yes: bool) -> Self {
        self.writable = Some(yes);
        self
    }

    /// Mark the field deprecated.
    pub fn deprecated(mut self, reason: impl Into<String>) -> Self {
        self.deprecated = Some(reason.into());
        self
    }

    /// Resolved model field name.
    pub fn resolved_field_name(&self) -> String {
        self.field_name
            .clone()
            .unwrap_or_else(|| camel_case(&self.column))
    }

    fn column_def(&self) -> Result<ColumnDef, OrmError> {
        let ty = column_type(&self.data_type);
        let mut def = ColumnDef::new_with_type(Alias::new(&self.column), ty.clone());
        if self.ddl_not_null {
            def.not_null();
        } else {
            def.null();
        }
        if self.unique {
            def.unique_key();
        }
        if let Some(default) = &self.default_value {
            let v = to_db_value(&ty, default).map_err(|e| {
                OrmError::msg(format!(
                    "model extension: default value for column `{}`: {e}",
                    self.column
                ))
            })?;
            def.default(v);
        }
        Ok(def)
    }

    fn alter_sql(
        &self,
        schema: Option<&str>,
        table: &str,
        backend: Backend,
    ) -> Result<String, OrmError> {
        if !is_plain_ident(&self.column) {
            return Err(OrmError::msg(format!(
                "model extension `{table}`: `{}` is not a plain SQL column name",
                self.column
            )));
        }
        let ty = column_type(&self.data_type);
        crate::geometry::require_postgres(
            table,
            std::iter::once((self.column.as_str(), &ty)),
            backend,
        )?;
        let stmt = Table::alter()
            .table(crate::table::table_name(schema, table))
            .add_column(self.column_def()?)
            .to_owned();
        Ok(backend.build_schema(&stmt).sql)
    }
}

/// One relationship added to a model.
#[derive(Debug, Clone)]
struct RelExt {
    name: String,
    kind: RelationshipKind,
    target: String,
    foreign_key: String,
    /// `target_key` for `BelongsTo`, `source_key` for `HasOne` / `HasMany` / `BelongsToMany`.
    key: Option<String>,
    /// `BelongsToMany`: join model name or plain join table name.
    through: Option<String>,
    /// `BelongsToMany`: join key pointing at `target`.
    other_key: Option<String>,
    /// `BelongsToMany`: key on `target` (defaults to target's primary key).
    target_key: Option<String>,
}

/// One exposed class or instance method added to a model.
#[derive(Clone)]
struct MethodExt {
    class: bool,
    mutation: bool,
    name: String,
    decl: ExposedMethod,
    handler: MethodFn,
}

/// One exposed instance-method transform added to a model.
#[derive(Clone)]
struct TransformExt {
    name: String,
    decl: ExposedMethod,
    handler: TransformFn,
}

/// Extensions collected for a single model.
#[derive(Clone, Default)]
pub struct ModelExtension {
    columns: Vec<ColumnExt>,
    sides: Vec<crate::side::SideTable>,
    relationships: Vec<RelExt>,
    hooks: Vec<(String, ModelHookFn)>,
    write_hooks: Vec<Arc<dyn crate::hook::WriteHook>>,
    methods: Vec<MethodExt>,
    transforms: Vec<TransformExt>,
    ignore_fields: Vec<String>,
    writable_fields: Vec<(String, bool)>,
    comment: Option<String>,
}

impl std::fmt::Debug for ModelExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelExtension")
            .field("columns", &self.columns)
            .field(
                "sides",
                &self.sides.iter().map(|s| &s.name).collect::<Vec<_>>(),
            )
            .field("relationships", &self.relationships)
            .field(
                "hooks",
                &self.hooks.iter().map(|(e, _)| e).collect::<Vec<_>>(),
            )
            .field("write_hooks", &self.write_hooks.len())
            .field(
                "methods",
                &self.methods.iter().map(|m| &m.name).collect::<Vec<_>>(),
            )
            .field(
                "transforms",
                &self.transforms.iter().map(|t| &t.name).collect::<Vec<_>>(),
            )
            .field("ignore_fields", &self.ignore_fields)
            .field("writable_fields", &self.writable_fields)
            .field("comment", &self.comment)
            .finish()
    }
}

impl ModelExtension {
    pub fn new() -> Self {
        Self::default()
    }

    /// Columns added by this extension, in registration order.
    pub fn columns(&self) -> &[ColumnExt] {
        &self.columns
    }

    /// Add a column (and its model field) to the model.
    pub fn column(mut self, col: ColumnExt) -> Self {
        self.columns.push(col);
        self
    }

    /// Side tables added by this extension, in registration order.
    pub fn sides(&self) -> &[crate::side::SideTable] {
        &self.sides
    }

    /// Add a flattened 1:1 side table ([`crate::side`]): its fields become
    /// the model's as `<side>.<field>`, read through a LEFT JOIN and
    /// written to the side's own table.
    pub fn side_table(mut self, side: crate::side::SideTable) -> Self {
        self.sides.push(side);
        self
    }

    /// Add a `belongsTo` relationship on this model pointing to `target`, using
    /// `foreign_key_field` (field name on this model, e.g. `"ownerId"`).
    pub fn belongs_to(
        self,
        name: impl Into<String>,
        target: impl Into<String>,
        foreign_key_field: impl Into<String>,
    ) -> Self {
        self.belongs_to_with(name, target, foreign_key_field, None)
    }

    /// Like [`Self::belongs_to`], specifying the target key field (defaults to
    /// the target model's primary key).
    pub fn belongs_to_with(
        mut self,
        name: impl Into<String>,
        target: impl Into<String>,
        foreign_key_field: impl Into<String>,
        target_key: Option<String>,
    ) -> Self {
        self.relationships.push(RelExt {
            name: name.into(),
            kind: RelationshipKind::BelongsTo,
            target: target.into(),
            foreign_key: foreign_key_field.into(),
            key: target_key,
            through: None,
            other_key: None,
            target_key: None,
        });
        self
    }

    /// Add a `hasMany` relationship on this model pointing to `target`, where
    /// `foreign_key_field` is the field on `target` (e.g. `"userId"`).
    pub fn has_many(
        self,
        name: impl Into<String>,
        target: impl Into<String>,
        foreign_key_field: impl Into<String>,
    ) -> Self {
        self.has_many_with(name, target, foreign_key_field, None)
    }

    /// Like [`Self::has_many`], specifying the source key field (defaults to
    /// this model's primary key).
    pub fn has_many_with(
        mut self,
        name: impl Into<String>,
        target: impl Into<String>,
        foreign_key_field: impl Into<String>,
        source_key: Option<String>,
    ) -> Self {
        self.relationships.push(RelExt {
            name: name.into(),
            kind: RelationshipKind::HasMany,
            target: target.into(),
            foreign_key: foreign_key_field.into(),
            key: source_key,
            through: None,
            other_key: None,
            target_key: None,
        });
        self
    }

    /// Add a `hasOne` relationship on this model pointing to `target`, where
    /// `foreign_key_field` is the field on `target` (e.g. `"userId"`).
    pub fn has_one(
        self,
        name: impl Into<String>,
        target: impl Into<String>,
        foreign_key_field: impl Into<String>,
    ) -> Self {
        self.has_one_with(name, target, foreign_key_field, None)
    }

    /// Like [`Self::has_one`], specifying the source key field (defaults to
    /// this model's primary key).
    pub fn has_one_with(
        mut self,
        name: impl Into<String>,
        target: impl Into<String>,
        foreign_key_field: impl Into<String>,
        source_key: Option<String>,
    ) -> Self {
        self.relationships.push(RelExt {
            name: name.into(),
            kind: RelationshipKind::HasOne,
            target: target.into(),
            foreign_key: foreign_key_field.into(),
            key: source_key,
            through: None,
            other_key: None,
            target_key: None,
        });
        self
    }

    /// Add a `belongsToMany` relationship on this model pointing to `target`
    /// through `through` (either a registered join model name or a plain join
    /// table name). `foreign_key` points at this model and `other_key` points
    /// at `target` (field names when `through` is a registered model, column
    /// names when it is a plain join table).
    pub fn belongs_to_many(
        self,
        name: impl Into<String>,
        target: impl Into<String>,
        through: impl Into<String>,
        foreign_key: impl Into<String>,
        other_key: impl Into<String>,
    ) -> Self {
        self.belongs_to_many_with(name, target, through, foreign_key, other_key, None, None)
    }

    /// Like [`Self::belongs_to_many`], specifying explicit source and target
    /// key fields (both default to the respective model's primary key).
    #[allow(clippy::too_many_arguments)]
    pub fn belongs_to_many_with(
        mut self,
        name: impl Into<String>,
        target: impl Into<String>,
        through: impl Into<String>,
        foreign_key: impl Into<String>,
        other_key: impl Into<String>,
        source_key: Option<String>,
        target_key: Option<String>,
    ) -> Self {
        self.relationships.push(RelExt {
            name: name.into(),
            kind: RelationshipKind::BelongsToMany,
            target: target.into(),
            foreign_key: foreign_key.into(),
            key: source_key,
            through: Some(through.into()),
            other_key: Some(other_key.into()),
            target_key,
        });
        self
    }

    /// Add a per-model hook (`beforeValidate`, `beforeCreate`, `beforeUpdate`,
    /// etc.).
    pub fn hook<F>(mut self, event: impl Into<String>, f: F) -> Self
    where
        F: Fn(&mut Value) -> Result<(), OrmError> + Send + Sync + 'static,
    {
        self.hooks.push((event.into(), Arc::new(f)));
        self
    }

    /// Add an async write hook that runs inside each row write's
    /// transaction ([`crate::hook`]), after the model's earlier ones.
    pub fn write_hook(mut self, hook: Arc<dyn crate::hook::WriteHook>) -> Self {
        self.write_hooks.push(hook);
        self
    }

    /// Add an exposed query class method on this model.
    pub fn class_method<F, Fut>(
        mut self,
        name: impl Into<String>,
        decl: ExposedMethod,
        f: F,
    ) -> Self
    where
        F: Fn(MethodCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, OrmError>> + Send + 'static,
    {
        self.methods.push(MethodExt {
            class: true,
            mutation: false,
            name: name.into(),
            decl,
            handler: Arc::new(move |call| Box::pin(f(call))),
        });
        self
    }

    /// Add an exposed mutation class method on this model.
    pub fn class_mutation<F, Fut>(
        mut self,
        name: impl Into<String>,
        decl: ExposedMethod,
        f: F,
    ) -> Self
    where
        F: Fn(MethodCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, OrmError>> + Send + 'static,
    {
        self.methods.push(MethodExt {
            class: true,
            mutation: true,
            name: name.into(),
            decl,
            handler: Arc::new(move |call| Box::pin(f(call))),
        });
        self
    }

    /// Add an exposed query instance method on this model.
    pub fn instance_method<F, Fut>(
        mut self,
        name: impl Into<String>,
        decl: ExposedMethod,
        f: F,
    ) -> Self
    where
        F: Fn(MethodCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, OrmError>> + Send + 'static,
    {
        self.methods.push(MethodExt {
            class: false,
            mutation: false,
            name: name.into(),
            decl,
            handler: Arc::new(move |call| Box::pin(f(call))),
        });
        self
    }

    /// Add an exposed mutation instance method on this model.
    pub fn instance_mutation<F, Fut>(
        mut self,
        name: impl Into<String>,
        decl: ExposedMethod,
        f: F,
    ) -> Self
    where
        F: Fn(MethodCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, OrmError>> + Send + 'static,
    {
        self.methods.push(MethodExt {
            class: false,
            mutation: true,
            name: name.into(),
            decl,
            handler: Arc::new(move |call| Box::pin(f(call))),
        });
        self
    }

    /// Add an exposed instance-method transform (`expose.instanceMethods.mutations`
    /// and [`crate::model::Methods::transforms`], invoked via the `apply` argument
    /// of create and update).
    pub fn transform<F>(mut self, name: impl Into<String>, decl: ExposedMethod, f: F) -> Self
    where
        F: Fn(TransformCall) -> Result<Value, OrmError> + Send + Sync + 'static,
    {
        self.transforms.push(TransformExt {
            name: name.into(),
            decl,
            handler: Arc::new(f),
        });
        self
    }

    /// Hide a field from generated projections (`definition.ignore_fields`).
    pub fn ignore(mut self, field: impl Into<String>) -> Self {
        self.ignore_fields.push(field.into());
        self
    }

    /// Mark a field writable (e.g. a foreign key field).
    pub fn writable(mut self, field: impl Into<String>) -> Self {
        self.writable_fields.push((field.into(), true));
        self
    }

    /// Mark a field read-only.
    pub fn readonly(mut self, field: impl Into<String>) -> Self {
        self.writable_fields.push((field.into(), false));
        self
    }

    /// Set the model's description comment.
    pub fn comment(mut self, text: impl Into<String>) -> Self {
        self.comment = Some(text.into());
        self
    }

    /// Merge another extension for the same model into `self` in order.
    pub fn merge(&mut self, other: ModelExtension) {
        self.columns.extend(other.columns);
        self.sides.extend(other.sides);
        self.relationships.extend(other.relationships);
        self.hooks.extend(other.hooks);
        self.write_hooks.extend(other.write_hooks);
        self.methods.extend(other.methods);
        self.transforms.extend(other.transforms);
        self.ignore_fields.extend(other.ignore_fields);
        self.writable_fields.extend(other.writable_fields);
        if other.comment.is_some() {
            self.comment = other.comment;
        }
    }
}

/// Composable model extensions, keyed by model name.
#[derive(Debug, Clone, Default)]
pub struct ModelExtensions {
    models: BTreeMap<String, ModelExtension>,
}

impl ModelExtensions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no extensions have been registered.
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    /// Whether any extension adds database columns.
    pub fn has_columns(&self) -> bool {
        self.models.values().any(|e| !e.columns.is_empty())
    }

    /// The merged extension registered for `model`, if any.
    pub fn get(&self, model: &str) -> Option<&ModelExtension> {
        self.models.get(model)
    }

    /// Iterate over every `(model_name, extension)` pair in deterministic order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &ModelExtension)> {
        self.models.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Extend `model` (any registered model name). Multiple calls for the same
    /// model merge in order.
    pub fn extend<F>(mut self, model: impl Into<String>, f: F) -> Self
    where
        F: FnOnce(ModelExtension) -> ModelExtension,
    {
        let ext = f(ModelExtension::new());
        self.models.entry(model.into()).or_default().merge(ext);
        self
    }

    /// Merge all extensions from `other` into `self` in order.
    pub fn merge(&mut self, other: ModelExtensions) {
        for (model, ext) in other.models {
            self.models.entry(model).or_default().merge(ext);
        }
    }

    /// Apply every registered extension to `registry`.
    ///
    /// Pass 1 validates and adds columns, metadata, hooks, methods, and
    /// transforms (upgrading models that gained columns to [`ExtendedEntity`]).
    /// Pass 2 resolves and adds relationships so cross-model references can
    /// target columns added in Pass 1.
    pub fn apply(&self, registry: &mut Registry) -> Result<(), DefinitionError> {
        // Validate target models exist first.
        for model_name in self.models.keys() {
            if !registry.models.contains_key(model_name) {
                return Err(DefinitionError(format!(
                    "model extension: unknown model `{model_name}`"
                )));
            }
        }

        // Pass 1: columns, field flags, comments, hooks, methods, and upgraded entity handles.
        for (model_name, ext) in &self.models {
            let m = registry
                .models
                .get_mut(model_name)
                .expect("validated above");

            let added_columns = !ext.columns.is_empty();
            for col in &ext.columns {
                if !is_plain_ident(&col.column) {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}`: `{}` is not a plain SQL column name",
                        col.column
                    )));
                }
                let field_name = col.resolved_field_name();
                if let Some(Err(e)) = crate::geometry::Geometry::from_data_type(&col.data_type) {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}.{field_name}`: {e}"
                    )));
                }
                if m.fields.contains_key(&field_name) {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}`: field `{field_name}` already exists"
                    )));
                }
                if m.fields.values().any(|f| f.column == col.column) {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}`: column `{}` already exists",
                        col.column
                    )));
                }
                if let Some(default) = &col.default_value {
                    let ty = column_type(&col.data_type);
                    if crate::geometry::Geometry::from_column_type(&ty).is_none() {
                        to_db_value(&ty, default).map_err(|e| {
                            DefinitionError(format!(
                                "model extension `{model_name}.{}`: invalid default value: {e}",
                                col.column
                            ))
                        })?;
                    }
                }

                let meta = FieldMeta {
                    name: field_name.clone(),
                    column: col.column.clone(),
                    data_type: col.data_type.clone(),
                    primary_key: false,
                    allow_null: col.allow_null,
                    auto_populated: col.default_value.is_some(),
                    default_value: col.default_value.clone(),
                    foreign_key: false,
                    foreign_target: None,
                    description: col.description.clone(),
                    writable: col.writable,
                    auto_increment: false,
                    ddl_not_null: col.ddl_not_null,
                    unique: col.unique,
                    deprecated: col.deprecated.clone(),
                    side: None,
                };
                m.fields.insert(field_name.clone(), meta);

                let fdef = FieldDefinition {
                    data_type: col.data_type.clone(),
                    field: Some(col.column.clone()),
                    allow_null: Some(col.allow_null),
                    default_value: col.default_value.clone(),
                    primary_key: false,
                    auto_increment: false,
                    unique: col.unique.then_some(Value::Bool(true)),
                    description: col.description.clone(),
                    comment: None,
                    writable: col.writable,
                    deprecated: col.deprecated.clone(),
                };
                m.definition.define.insert(field_name, fdef);
            }

            if let Some(comment) = &ext.comment {
                m.definition.comment = Some(comment.clone());
            }

            for field in &ext.ignore_fields {
                if !m.definition.ignore_fields.contains(field) {
                    m.definition.ignore_fields.push(field.clone());
                }
            }

            for (field, writable) in &ext.writable_fields {
                let Some(f) = m.fields.get_mut(field) else {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}`: unknown field `{field}`"
                    )));
                };
                f.writable = Some(*writable);
                if let Some(d) = m.definition.define.get_mut(field) {
                    d.writable = Some(*writable);
                }
            }

            for (event, hook) in &ext.hooks {
                m.methods
                    .hooks
                    .entry(event.clone())
                    .or_default()
                    .push(hook.clone());
            }
            for hook in &ext.write_hooks {
                m.methods.write_hooks.push(hook.clone());
            }

            for method in &ext.methods {
                let target_map = match (method.class, method.mutation) {
                    (true, false) => &mut m.definition.expose.class_methods.query,
                    (true, true) => &mut m.definition.expose.class_methods.mutations,
                    (false, false) => &mut m.definition.expose.instance_methods.query,
                    (false, true) => &mut m.definition.expose.instance_methods.mutations,
                };
                let impls = if method.class {
                    &mut m.methods.class
                } else {
                    &mut m.methods.instance
                };
                if target_map.contains_key(&method.name) || impls.contains_key(&method.name) {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}`: method `{}` already exists",
                        method.name
                    )));
                }
                target_map.insert(method.name.clone(), method.decl.clone());
                impls.insert(method.name.clone(), method.handler.clone());
            }

            for tr in &ext.transforms {
                let target_map = &mut m.definition.expose.instance_methods.mutations;
                if target_map.contains_key(&tr.name) || m.methods.transforms.contains_key(&tr.name)
                {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}`: transform `{}` already exists",
                        tr.name
                    )));
                }
                target_map.insert(tr.name.clone(), tr.decl.clone());
                m.methods
                    .transforms
                    .insert(tr.name.clone(), tr.handler.clone());
            }

            for side in &ext.sides {
                crate::side::attach(m, side.clone())?;
            }

            if added_columns || !ext.sides.is_empty() {
                // a model with sides reads and writes through TableEntity
                // (which joins them), keeping its base's schema registration
                let base = m.entity.take();
                m.entity = Some(EntityHandle(Arc::new(ExtendedEntity::of(base, m))));
            }
        }

        // Pass 2: relationships (can reference columns added in Pass 1).
        let mut needs_attach = false;
        for (model_name, ext) in &self.models {
            for rel in &ext.relationships {
                if !registry.models.contains_key(&rel.target) {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}.{}`: unknown target model `{}`",
                        rel.name, rel.target
                    )));
                }
                if registry.models[model_name]
                    .associations
                    .contains_key(&rel.name)
                {
                    return Err(DefinitionError(format!(
                        "model extension `{model_name}`: relationship `{}` already exists",
                        rel.name
                    )));
                }

                let mut rel_options = RelationshipOptions::default();
                let assoc = match rel.kind {
                    RelationshipKind::BelongsTo => {
                        if !registry.models[model_name]
                            .fields
                            .contains_key(&rel.foreign_key)
                        {
                            return Err(DefinitionError(format!(
                                "model extension `{model_name}.{}`: `{model_name}` has no field `{}`",
                                rel.name, rel.foreign_key
                            )));
                        }
                        let target_key = rel
                            .key
                            .clone()
                            .unwrap_or_else(|| registry.models[&rel.target].primary_key.clone());
                        if !registry.models[&rel.target]
                            .fields
                            .contains_key(&target_key)
                        {
                            return Err(DefinitionError(format!(
                                "model extension `{model_name}.{}`: `{}` has no key field `{target_key}`",
                                rel.name, rel.target
                            )));
                        }
                        mark_fk(
                            registry.models.get_mut(model_name).expect("source"),
                            &rel.foreign_key,
                            &rel.target,
                        );
                        Association::direct(
                            &rel.name,
                            rel.kind,
                            model_name,
                            &rel.target,
                            rel.foreign_key.clone(),
                            target_key,
                        )
                    }
                    RelationshipKind::HasMany | RelationshipKind::HasOne => {
                        let source_key = rel
                            .key
                            .clone()
                            .unwrap_or_else(|| registry.models[model_name].primary_key.clone());
                        if !registry.models[model_name].fields.contains_key(&source_key) {
                            return Err(DefinitionError(format!(
                                "model extension `{model_name}.{}`: `{model_name}` has no key field `{source_key}`",
                                rel.name
                            )));
                        }
                        if !registry.models[&rel.target]
                            .fields
                            .contains_key(&rel.foreign_key)
                        {
                            return Err(DefinitionError(format!(
                                "model extension `{model_name}.{}`: `{}` has no field `{}`",
                                rel.name, rel.target, rel.foreign_key
                            )));
                        }
                        mark_fk(
                            registry.models.get_mut(&rel.target).expect("target"),
                            &rel.foreign_key,
                            model_name,
                        );
                        Association::direct(
                            &rel.name,
                            rel.kind,
                            model_name,
                            &rel.target,
                            rel.foreign_key.clone(),
                            source_key,
                        )
                    }
                    RelationshipKind::BelongsToMany => {
                        let through = rel.through.clone().ok_or_else(|| {
                            DefinitionError(format!(
                                "model extension `{model_name}.{}`: belongsToMany requires `through`",
                                rel.name
                            ))
                        })?;
                        let other_key = rel.other_key.clone().ok_or_else(|| {
                            DefinitionError(format!(
                                "model extension `{model_name}.{}`: belongsToMany requires `other_key`",
                                rel.name
                            ))
                        })?;
                        let source_key = rel
                            .key
                            .clone()
                            .unwrap_or_else(|| registry.models[model_name].primary_key.clone());
                        if !registry.models[model_name].fields.contains_key(&source_key) {
                            return Err(DefinitionError(format!(
                                "model extension `{model_name}.{}`: `{model_name}` has no key field `{source_key}`",
                                rel.name
                            )));
                        }
                        let target_key = rel
                            .target_key
                            .clone()
                            .unwrap_or_else(|| registry.models[&rel.target].primary_key.clone());
                        if !registry.models[&rel.target]
                            .fields
                            .contains_key(&target_key)
                        {
                            return Err(DefinitionError(format!(
                                "model extension `{model_name}.{}`: `{}` has no key field `{target_key}`",
                                rel.name, rel.target
                            )));
                        }
                        let through_model = registry.models.contains_key(&through);
                        let join = if through_model {
                            if !registry.models[&through]
                                .fields
                                .contains_key(&rel.foreign_key)
                            {
                                return Err(DefinitionError(format!(
                                    "model extension `{model_name}.{}`: join model `{through}` has no field `{}`",
                                    rel.name, rel.foreign_key
                                )));
                            }
                            if !registry.models[&through].fields.contains_key(&other_key) {
                                return Err(DefinitionError(format!(
                                    "model extension `{model_name}.{}`: join model `{through}` has no field `{other_key}`",
                                    rel.name
                                )));
                            }
                            mark_fk(
                                registry.models.get_mut(&through).expect("through"),
                                &rel.foreign_key,
                                model_name,
                            );
                            mark_fk(
                                registry.models.get_mut(&through).expect("through"),
                                &other_key,
                                &rel.target,
                            );
                            None
                        } else {
                            needs_attach = true;
                            Some(JoinTable {
                                table: through.clone(),
                                schema: registry
                                    .models
                                    .get(model_name)
                                    .and_then(|m| m.schema.clone()),
                                timestamps: None,
                                entity: None,
                            })
                        };
                        rel_options.through = Some(through.clone());
                        Association {
                            name: rel.name.clone(),
                            kind: RelationshipKind::BelongsToMany,
                            source: model_name.clone(),
                            target: rel.target.clone(),
                            foreign_key: rel.foreign_key.clone(),
                            source_key,
                            other_key: Some(other_key),
                            target_key: Some(target_key),
                            through: Some(through),
                            through_model,
                            join,
                        }
                    }
                };

                let m = registry.models.get_mut(model_name).expect("source");
                m.definition.relationships.push(Relationship {
                    kind: rel.kind,
                    model: rel.target.clone(),
                    name: rel.name.clone(),
                    options: rel_options,
                });
                m.associations.insert(rel.name.clone(), assoc);
            }
        }

        if needs_attach {
            registry.attach_tables();
        }
        crate::side::validate(registry)?;

        Ok(())
    }

    /// Generate portable `ALTER TABLE ... ADD COLUMN ...` SQL statements for
    /// every extended column on `backend`.
    pub fn alter_statements(
        &self,
        registry: &Registry,
        backend: Backend,
    ) -> Result<Vec<String>, OrmError> {
        let mut out = Vec::new();
        for (model_name, ext) in &self.models {
            if ext.columns.is_empty() {
                continue;
            }
            let model = registry.model(model_name).ok_or_else(|| {
                OrmError::msg(format!("model extension: unknown model `{model_name}`"))
            })?;
            for col in &ext.columns {
                out.push(col.alter_sql(model.schema.as_deref(), &model.table, backend)?);
            }
        }
        Ok(out)
    }

    /// Idempotently add any missing extension columns to their tables.
    ///
    /// Checks existing columns from the database catalog first
    /// (`PRAGMA table_info` on SQLite, `information_schema.columns` on
    /// Postgres/MySQL), so when every column is already present this takes
    /// **zero table locks** and runs no `ALTER TABLE` statements. Returns the
    /// number of columns added.
    pub async fn apply_columns(
        &self,
        conn: &dyn Connection,
        registry: &Registry,
    ) -> Result<usize, OrmError> {
        if !self.has_columns() {
            return Ok(0);
        }
        let conn = conn.for_writes();
        let backend = conn.backend();
        let mut added = 0usize;

        for (model_name, ext) in &self.models {
            if ext.columns.is_empty() {
                continue;
            }
            let model = registry.model(model_name).ok_or_else(|| {
                OrmError::msg(format!("model extension: unknown model `{model_name}`"))
            })?;
            let existing =
                existing_columns(conn, backend, model.schema.as_deref(), &model.table).await?;
            for col in &ext.columns {
                if existing.contains(&col.column) {
                    continue;
                }
                let sql = col.alter_sql(model.schema.as_deref(), &model.table, backend)?;
                conn.execute(Stmt::raw(sql)).await?;
                added += 1;
            }
        }
        Ok(added)
    }
}

impl Registry {
    /// Apply a set of [`ModelExtensions`] to this registry.
    ///
    /// Works identically for SeaORM-described registries (`Models::registry`),
    /// `Definition`-based registries (`Registry::new`), and Diesel-described
    /// registries.
    pub fn apply_extensions(&mut self, ext: &ModelExtensions) -> Result<(), DefinitionError> {
        ext.apply(self)
    }
}

fn mark_fk(model: &mut Model, field: &str, target: &str) {
    if let Some(f) = model.fields.get_mut(field) {
        f.foreign_key = true;
        f.foreign_target.get_or_insert_with(|| target.to_string());
    }
}

async fn existing_columns(
    conn: &dyn Connection,
    backend: Backend,
    schema: Option<&str>,
    table: &str,
) -> Result<BTreeSet<String>, OrmError> {
    let text = |s: &str| SqlValue::String(Some(s.to_string()));
    // a model with a schema is looked up in it (SQLite: an attached database)
    let (stmt, col_name) = match (backend, schema) {
        (Backend::Sqlite, None) => (
            Stmt::new("SELECT name FROM pragma_table_info(?)", vec![text(table)]),
            "name",
        ),
        (Backend::Sqlite, Some(s)) => (
            Stmt::new(
                "SELECT name FROM pragma_table_info(?, ?)",
                vec![text(table), text(s)],
            ),
            "name",
        ),
        (Backend::Postgres, None) => (
            Stmt::new(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = $1",
                vec![text(table)],
            ),
            "column_name",
        ),
        (Backend::Postgres, Some(s)) => (
            Stmt::new(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = $1 AND table_name = $2",
                vec![text(s), text(table)],
            ),
            "column_name",
        ),
        (Backend::MySql, None) => (
            Stmt::new(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = DATABASE() AND table_name = ?",
                vec![text(table)],
            ),
            "column_name",
        ),
        (Backend::MySql, Some(s)) => (
            Stmt::new(
                "SELECT column_name FROM information_schema.columns \
                 WHERE table_schema = ? AND table_name = ?",
                vec![text(s), text(table)],
            ),
            "column_name",
        ),
    };
    let specs = [ColumnSpec::new(col_name, ColumnType::Text)];
    let rows = conn.query(stmt, &specs).await?;
    let mut out = BTreeSet::new();
    for row in rows {
        if let Some(SqlValue::String(Some(name))) = row.into_iter().next() {
            out.insert(name);
        }
    }
    Ok(out)
}

/// Entity handle for a model extended with extra columns: preserves the base
/// entity's `register_schema` (when `sea-orm` is enabled) while executing all
/// queries, writes, and `CREATE TABLE` DDL via [`TableEntity`] over the full
/// merged column set (supporting PostGIS geometry columns as well).
pub struct ExtendedEntity {
    base: Option<EntityHandle>,
    table: TableEntity,
}

impl ExtendedEntity {
    /// Wrap `base` with an explicit [`TableEntity`].
    pub fn new(base: Option<EntityHandle>, table: TableEntity) -> Self {
        ExtendedEntity { base, table }
    }

    /// Build an [`ExtendedEntity`] for `model`, keeping `base` for schema
    /// registration and routing runtime operations through `TableEntity::of(model)`.
    pub fn of(base: Option<EntityHandle>, model: &Model) -> Self {
        ExtendedEntity {
            base,
            table: TableEntity::of(model),
        }
    }

    /// The underlying base entity handle, if any.
    pub fn base(&self) -> Option<&EntityHandle> {
        self.base.as_ref()
    }

    /// The merged [`TableEntity`] handling runtime reads and writes.
    pub fn table_entity(&self) -> &TableEntity {
        &self.table
    }
}

impl DynEntity for ExtendedEntity {
    fn table(&self) -> &str {
        self.table.table()
    }

    fn find<'a>(
        &'a self,
        db: Db<'a>,
        q: Find,
    ) -> BoxFut<'a, Result<Vec<Map<String, Value>>, OrmError>> {
        self.table.find(db, q)
    }

    fn count<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>> {
        self.table.count(db, condition)
    }

    fn count_sides<'a>(
        &'a self,
        db: Db<'a>,
        condition: Condition,
        sides: Vec<String>,
    ) -> BoxFut<'a, Result<u64, OrmError>> {
        self.table.count_sides(db, condition, sides)
    }

    fn columns(&self) -> Vec<ColumnSpec> {
        self.table.columns()
    }

    fn insert<'a>(
        &'a self,
        db: Db<'a>,
        values: Map<String, Value>,
    ) -> BoxFut<'a, Result<Map<String, Value>, OrmError>> {
        self.table.insert(db, values)
    }

    fn update<'a>(
        &'a self,
        db: Db<'a>,
        values: Map<String, Value>,
        condition: Condition,
    ) -> BoxFut<'a, Result<u64, OrmError>> {
        self.table.update(db, values, condition)
    }

    fn delete<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>> {
        self.table.delete(db, condition)
    }

    #[cfg(feature = "sea-orm")]
    fn register_schema(&self, builder: sea_orm::SchemaBuilder) -> sea_orm::SchemaBuilder {
        match &self.base {
            Some(base) => base.0.register_schema(builder),
            None => builder,
        }
    }

    fn create_table(&self, backend: Backend) -> TableCreateStatement {
        self.table.create_table(backend)
    }

    fn try_create_table(&self, backend: Backend) -> Result<TableCreateStatement, OrmError> {
        self.table.try_create_table(backend)
    }
}
