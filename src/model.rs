//! Resolved models: what gqlize reads through ormize's `getFields` /
//! `getAssociations`, rebuilt the way Sequelize builds it.
//!
//! Sequelize decides the shape every generated type follows:
//!
//! - an `id` primary key (`INTEGER`, auto-increment) goes **first** when the
//!   definition declares no primary key;
//! - `createdAt` / `updatedAt` (and `deletedAt` for a paranoid model) are
//!   appended after the declared columns;
//! - a relationship adds its foreign key column afterwards: `belongsTo` on the
//!   source model, `hasOne` / `hasMany` on the target, in definition order.

use indexmap::IndexMap;

use crate::definition::{DataType, Definition, FieldDefinition, RelationshipKind};

/// One column, as gqlize's `DefinitionFieldMeta` describes it.
#[derive(Debug, Clone)]
pub struct FieldMeta {
    /// The gqlize field name.
    pub name: String,
    /// The database column.
    pub column: String,
    pub data_type: DataType,
    pub primary_key: bool,
    /// Only `allowNull: true` counts (gqlize reads `attr.allowNull === true`).
    pub allow_null: bool,
    /// Auto-increment, or a default value: optional on create.
    pub auto_populated: bool,
    pub default_value: Option<serde_json::Value>,
    pub foreign_key: bool,
    /// The model a foreign key points at.
    pub foreign_target: Option<String>,
    pub description: Option<String>,
    pub writable: Option<bool>,
    pub auto_increment: bool,
    /// The column is `NOT NULL` in the database: only an explicit
    /// `allowNull: false` (or a timestamp), unlike `allow_null` above.
    pub ddl_not_null: bool,
    pub unique: bool,
    /// The column's own deprecation (`define[field].deprecated`; the
    /// definition's `deprecations.fields` map wins over it).
    pub deprecated: Option<String>,
    /// The side table ([`Model::sides`]) the field lives in: a flattened
    /// field `reports.category` has `side: Some("reports")` and its column
    /// is the side's own (`category`). `None`: a column of the model's own
    /// table.
    pub side: Option<String>,
}

/// One relationship, resolved (gqlize's `Association`).
#[derive(Debug, Clone)]
pub struct Association {
    pub name: String,
    pub kind: RelationshipKind,
    pub source: String,
    pub target: String,
    /// The foreign key column: on the source for `belongsTo`, on the target
    /// for `hasOne` / `hasMany`.
    pub foreign_key: String,
    /// The key the foreign key refers to: the target's primary key for
    /// `belongsTo`, the source's for `hasOne` / `hasMany` / `belongsToMany`.
    pub source_key: String,
    /// `belongsToMany`: the join column pointing at the target.
    pub other_key: Option<String>,
    /// `belongsToMany`: the target key the other key refers to.
    pub target_key: Option<String>,
    /// `belongsToMany`: the join model's name when it is a registered model
    /// (through mode), else the join table's name.
    pub through: Option<String>,
    /// `belongsToMany`: the join model is registered (gqlize `throughModel`).
    pub through_model: bool,
    /// `belongsToMany` over an unregistered join table.
    pub join: Option<JoinTable>,
}

/// A join table no model represents (a plain many-to-many). Its columns are
/// the association's `foreign_key` / `other_key`.
#[derive(Debug, Clone)]
pub struct JoinTable {
    pub table: String,
    /// The schema the join table lives in: its source model's.
    pub schema: Option<String>,
    /// The `createdAt` / `updatedAt` columns Sequelize stamps on new links.
    pub timestamps: Option<(String, String)>,
    /// The junction's operations (a SeaORM junction entity, or a
    /// [`crate::table::TableEntity`] once the registry attaches tables).
    pub entity: Option<crate::entity::EntityHandle>,
}

impl Association {
    /// A `belongsTo` / `hasOne` / `hasMany` association.
    pub fn direct(
        name: &str,
        kind: RelationshipKind,
        source: &str,
        target: &str,
        foreign_key: String,
        source_key: String,
    ) -> Self {
        Association {
            name: name.to_string(),
            kind,
            source: source.to_string(),
            target: target.to_string(),
            foreign_key,
            source_key,
            other_key: None,
            target_key: None,
            through: None,
            through_model: false,
            join: None,
        }
    }

    pub fn is_btm(&self) -> bool {
        self.kind == RelationshipKind::BelongsToMany
    }

    /// A `belongsToMany`'s join table and its two key columns
    /// (`foreign_key` → source, `other_key` → target).
    /// A `belongsToMany`'s join table as statements name it (schema
    /// qualified when the join model, or for a plain join table the source
    /// model, has a schema).
    pub fn join_table_name(&self, registry: &Registry) -> Option<sea_query::TableName> {
        if self.through_model {
            let jm = registry.model(self.through.as_ref()?)?;
            Some(jm.table_name())
        } else {
            let j = self.join.as_ref()?;
            Some(crate::table::table_name(j.schema.as_deref(), &j.table))
        }
    }

    pub fn join_columns(&self, registry: &Registry) -> Option<(String, String, String)> {
        let other = self.other_key.as_ref()?;
        if self.through_model {
            let jm = registry.model(self.through.as_ref()?)?;
            let col = |f: &str| {
                jm.field(f)
                    .map(|x| x.column.clone())
                    .unwrap_or_else(|| f.to_string())
            };
            Some((jm.table.clone(), col(&self.foreign_key), col(other)))
        } else {
            let j = self.join.as_ref()?;
            Some((j.table.clone(), self.foreign_key.clone(), other.clone()))
        }
    }
}

/// A resolved model.
#[derive(Debug, Clone)]
pub struct Model {
    pub name: String,
    pub table: String,
    /// The database schema the table lives in (`options.schema`, or a SeaORM
    /// entity's `schema_name`); `None` is unqualified.
    pub schema: Option<String>,
    pub definition: Definition,
    pub fields: IndexMap<String, FieldMeta>,
    pub associations: IndexMap<String, Association>,
    /// The (first) primary key field.
    pub primary_key: String,
    /// Every primary key field (a join model's key is composite).
    pub primary_keys: Vec<String>,
    /// The optimistic-locking version field (`options.version`).
    pub version: Option<String>,
    /// The model's operations: its SeaORM entity, or a
    /// [`crate::table::TableEntity`] over its fields (every registry
    /// attaches one to models without an entity).
    pub entity: Option<crate::entity::EntityHandle>,
    /// Implementations of the definition's class and instance methods.
    pub methods: Methods,
    /// Flattened 1:1 extension side tables, by name ([`crate::side`]):
    /// their fields are in [`Self::fields`] as `<side>.<field>`.
    pub sides: IndexMap<String, crate::side::SideTable>,
}

/// What a method implementation is called with.
pub struct MethodCall {
    pub model: String,
    pub method: String,
    /// The GraphQL arguments, coerced.
    pub args: serde_json::Map<String, serde_json::Value>,
    /// The request context (as `permission.scope` sees it).
    pub context: serde_json::Value,
    /// An instance method's row (field-keyed); `None` for a class method.
    pub row: Option<serde_json::Map<String, serde_json::Value>>,
    pub conn: crate::adapter::Pool,
    pub registry: std::sync::Arc<Registry>,
}

impl MethodCall {
    /// A reader over the registry, for queries in a method.
    pub fn reader(&self) -> crate::read::Reader<'_> {
        crate::read::Reader::new(&self.registry, self.conn.backend())
    }
}

type MethodFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<serde_json::Value, crate::OrmError>> + Send>,
>;

/// A method implementation. It returns JSON: a scalar, a field-keyed row (an
/// object) for a model type, or a list.
pub type MethodFn = std::sync::Arc<dyn Fn(MethodCall) -> MethodFuture + Send + Sync>;

/// A model's method implementations (gqlize `classMethods` / `instanceMethods`).
#[derive(Clone, Default)]
pub struct Methods {
    pub class: IndexMap<String, MethodFn>,
    pub instance: IndexMap<String, MethodFn>,
    /// `where` operators: the operator's value → a portable `where` on the
    /// model, ANDed in its place.
    pub where_operators: IndexMap<String, WhereOperatorFn>,
    /// gqlize's `definition.before`: reshapes a query's options or a
    /// mutation's input, or vets a row about to be deleted.
    pub before: Option<HookFn>,
    /// gqlize's `definition.after`: reshapes every row a read or mutation
    /// returns.
    pub after: Option<HookFn>,
    /// Sequelize-style model hooks (`hooks.beforeCreate`, ...), by name, run
    /// in order: each changes the row (or find options) it is handed.
    pub hooks: IndexMap<String, Vec<ModelHookFn>>,
    /// Instance-method transforms (`expose.instanceMethods.mutations`, the
    /// `apply` argument): given the method's arguments and the values being
    /// written (create) or the live row (update), a partial set of values.
    pub transforms: IndexMap<String, TransformFn>,
    /// An exposed method's `orderBy` function: the direction (descending?)
    /// → the order entries it stands for.
    pub order_by: IndexMap<String, OrderByFn>,
    /// `override.<field>.output`: the field's value from the row.
    pub override_output: IndexMap<String, OverrideOutputFn>,
    /// `override.<field>.input`: the written value from the given one.
    pub override_input: IndexMap<String, OverrideInputFn>,
    /// An exposed method's `input`: reshapes a root list's query when the
    /// method is selected (after `definition.before`).
    pub inputs: IndexMap<String, MethodInputFn>,
    /// Async hooks around each row write of the model, inside its
    /// transaction ([`crate::hook`]); after the registry's.
    pub write_hooks: crate::hook::WriteHooks,
}

/// What an exposed method's `input` is called with: the query's
/// `{where, limit, offset}` (what `definition.before` sees), the method
/// field's arguments, and the request context. It returns the params to use.
pub struct MethodInputCall {
    pub params: serde_json::Value,
    pub args: serde_json::Value,
    pub context: serde_json::Value,
}

pub type MethodInputFn = std::sync::Arc<
    dyn Fn(MethodInputCall) -> Result<serde_json::Value, crate::OrmError> + Send + Sync,
>;

/// What a transform is called with.
pub struct TransformCall {
    pub args: serde_json::Value,
    /// The values being created, or the row being updated (with what earlier
    /// transforms wrote).
    pub target: serde_json::Map<String, serde_json::Value>,
    pub context: serde_json::Value,
}

/// An instance-method transform: returns the values it writes (an object).
pub type TransformFn = std::sync::Arc<
    dyn Fn(TransformCall) -> Result<serde_json::Value, crate::OrmError> + Send + Sync,
>;

/// An exposed method's `orderBy` function.
pub type OrderByFn = std::sync::Arc<dyn Fn(bool) -> Vec<(String, bool)> + Send + Sync>;

/// `override.<field>.output(row, args, context)`.
pub type OverrideOutputFn = std::sync::Arc<
    dyn Fn(
            &serde_json::Map<String, serde_json::Value>,
            &serde_json::Value,
            &serde_json::Value,
        ) -> Result<serde_json::Value, crate::OrmError>
        + Send
        + Sync,
>;

/// `override.<field>.input(value, args, context)`: `None` in, the field
/// was not given; `None` out, leave it as it is.
pub type OverrideInputFn = std::sync::Arc<
    dyn Fn(
            Option<&serde_json::Value>,
            &serde_json::Value,
            &serde_json::Value,
        ) -> Result<Option<serde_json::Value>, crate::OrmError>
        + Send
        + Sync,
>;

/// A Sequelize-style model hook: it changes the value in place (the row for
/// `before/afterCreate`, `Update`, `Save`, `Destroy`, `Restore`, `Validate`).
pub type ModelHookFn =
    std::sync::Arc<dyn Fn(&mut serde_json::Value) -> Result<(), crate::OrmError> + Send + Sync>;

/// gqlize `Events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Query = 1,
    MutationCreate = 2,
    MutationUpdate = 3,
    MutationDelete = 4,
    Output = 5,
}

/// A `before` / `after` hook's call.
pub struct HookCall {
    pub event: Event,
    /// `before`: the params (`{where, limit, offset}` for a query, the input
    /// for a create / update, the row for a delete). `after`: the row.
    pub value: serde_json::Value,
    /// The operation's GraphQL arguments.
    pub args: serde_json::Value,
    pub context: serde_json::Value,
}

/// A `before` / `after` hook: returns the value to carry on with.
pub type HookFn =
    std::sync::Arc<dyn Fn(HookCall) -> Result<serde_json::Value, crate::OrmError> + Send + Sync>;

impl Model {
    /// utilize `deprecationFor(definition, "fields", key, declared)`: the
    /// definition's `deprecations.fields` map wins, else the column's own;
    /// an empty reason is no deprecation.
    pub fn field_deprecation(&self, key: &str) -> Option<String> {
        self.definition
            .deprecations
            .fields
            .get(key)
            .filter(|r| !r.is_empty())
            .cloned()
            .or_else(|| self.fields.get(key).and_then(|f| f.deprecated.clone()))
            .or_else(|| {
                self.definition
                    .define
                    .get(key)
                    .and_then(|f| f.deprecated.clone())
            })
            .filter(|r| !r.is_empty())
    }

    /// Run the model hooks named `names`, in order, over `value`.
    pub fn run_hooks(
        &self,
        names: &[&str],
        value: &mut serde_json::Value,
    ) -> Result<(), crate::OrmError> {
        for n in names {
            for h in self.methods.hooks.get(*n).into_iter().flatten() {
                h(value)?;
            }
        }
        Ok(())
    }

    /// Run `definition.before` (identity without one).
    pub fn before(
        &self,
        event: Event,
        value: serde_json::Value,
        args: &serde_json::Value,
        context: &serde_json::Value,
    ) -> Result<serde_json::Value, crate::OrmError> {
        match &self.methods.before {
            Some(f) => f(HookCall {
                event,
                value,
                args: args.clone(),
                context: context.clone(),
            }),
            None => Ok(value),
        }
    }

    /// gqlize `processAfter`: run `definition.after`, then take its
    /// `override` when it set one.
    pub fn after(
        &self,
        event: Event,
        value: serde_json::Value,
        args: &serde_json::Value,
        context: &serde_json::Value,
    ) -> Result<serde_json::Value, crate::OrmError> {
        let Some(f) = &self.methods.after else {
            return Ok(value);
        };
        let n = f(HookCall {
            event,
            value,
            args: args.clone(),
            context: context.clone(),
        })?;
        Ok(match n.get("override") {
            Some(o) if !o.is_null() => o.clone(),
            _ => n,
        })
    }
}

/// A custom `where` operator (gqlize `whereOperators`).
pub type WhereOperatorFn = std::sync::Arc<
    dyn Fn(&serde_json::Value) -> Result<serde_json::Value, crate::OrmError> + Send + Sync,
>;

impl std::fmt::Debug for Methods {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Methods")
            .field("class", &self.class.keys().collect::<Vec<_>>())
            .field("instance", &self.instance.keys().collect::<Vec<_>>())
            .field(
                "where_operators",
                &self.where_operators.keys().collect::<Vec<_>>(),
            )
            .field("before", &self.before.is_some())
            .field("hooks", &self.hooks.keys().collect::<Vec<_>>())
            .field(
                "override_output",
                &self.override_output.keys().collect::<Vec<_>>(),
            )
            .field(
                "override_input",
                &self.override_input.keys().collect::<Vec<_>>(),
            )
            .field("after", &self.after.is_some())
            .field("write_hooks", &self.write_hooks)
            .finish()
    }
}

/// Wrap an async closure as a [`MethodFn`].
pub fn method_fn<F, Fut>(f: F) -> MethodFn
where
    F: Fn(MethodCall) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<serde_json::Value, crate::OrmError>> + Send + 'static,
{
    std::sync::Arc::new(move |call| Box::pin(f(call)))
}

impl Model {
    pub fn field(&self, name: &str) -> Option<&FieldMeta> {
        self.fields.get(name)
    }

    /// The model's table as statements name it: `schema.table` when the
    /// model has a schema.
    pub fn table_name(&self) -> sea_query::TableName {
        crate::table::table_name(self.schema.as_deref(), &self.table)
    }

    /// One of the model's columns qualified by its table (and schema):
    /// `schema.table.column`, for a statement that reads the table without
    /// an alias.
    pub fn column_name(&self, column: &str) -> sea_query::ColumnName {
        crate::table::column_name(self.schema.as_deref(), &self.table, column)
    }

    pub fn soft_deletes(&self) -> bool {
        self.definition.options.paranoid
    }

    /// `options.softDelete` needs a paranoid model and fields of the model.
    pub fn validate_soft_delete(&self) -> Result<(), DefinitionError> {
        let extra = &self.definition.options.soft_delete;
        if extra.is_empty() {
            return Ok(());
        }
        if !self.soft_deletes() {
            return Err(DefinitionError(format!(
                "'{}' sets softDelete columns but is not paranoid: they are written with deletedAt.",
                self.name
            )));
        }
        for field in extra.keys() {
            if self.field(field).is_none() || field == "deletedAt" {
                return Err(DefinitionError(format!(
                    "softDelete column '{field}' on '{}' is not a field of the model (deletedAt is always written).",
                    self.name
                )));
            }
        }
        Ok(())
    }
}

/// Every model, in definition order.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub models: IndexMap<String, Model>,
    /// gqlize's `options.cache`: the read cache, off unless set.
    pub cache: Option<std::sync::Arc<crate::cache::ReadCache>>,
    /// The host's plugins ([`crate::plugin`]).
    pub plugins: crate::plugin::Plugins,
    /// Async hooks around every model's row writes, inside their
    /// transaction ([`crate::hook`]); before each model's own.
    pub write_hooks: crate::hook::WriteHooks,
}

/// A problem in the definitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionError(pub String);

impl std::fmt::Display for DefinitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DefinitionError {}

impl Registry {
    pub fn new(definitions: Vec<Definition>) -> Result<Registry, DefinitionError> {
        let mut models: IndexMap<String, Model> = IndexMap::new();
        for def in definitions {
            if models.contains_key(&def.name) {
                return Err(DefinitionError(format!(
                    "model `{}` is defined twice",
                    def.name
                )));
            }
            def.validate_filters().map_err(DefinitionError)?;
            for (field, f) in &def.define {
                if let Some(Err(e)) = crate::geometry::Geometry::from_data_type(&f.data_type) {
                    return Err(DefinitionError(format!("`{}.{field}`: {e}", def.name)));
                }
            }
            let m = base_model(def);
            m.validate_soft_delete()?;
            models.insert(m.name.clone(), m);
        }

        // relationships, in definition order, add their foreign keys
        let names: Vec<String> = models.keys().cloned().collect();
        for source in &names {
            let rels = models[source].definition.relationships.clone();
            for rel in rels {
                if !models.contains_key(&rel.model) {
                    return Err(DefinitionError(format!(
                        "relationship `{source}.{}` targets `{}`, which is not defined",
                        rel.name, rel.model
                    )));
                }
                let assoc = match rel.kind {
                    RelationshipKind::BelongsTo => {
                        let target_pk = models[&rel.model].primary_key.clone();
                        let fk = rel.options.foreign_key.clone().unwrap_or_else(|| {
                            sequelize_camelize(&format!("{}_{target_pk}", rel.name))
                        });
                        add_foreign_key(&mut models, source, &fk, &rel.model, &target_pk);
                        Association::direct(
                            &rel.name,
                            rel.kind,
                            source,
                            &rel.model,
                            fk,
                            rel.options.target_key.clone().unwrap_or(target_pk),
                        )
                    }
                    RelationshipKind::HasOne | RelationshipKind::HasMany => {
                        let source_pk = models[source].primary_key.clone();
                        let fk = rel.options.foreign_key.clone().unwrap_or_else(|| {
                            // Sequelize: hasMany keys on the source's singular
                            // name, hasOne on its alias, singularized
                            let base = if rel.kind == RelationshipKind::HasOne {
                                singularize(&rel.name)
                            } else {
                                singularize(source)
                            };
                            sequelize_camelize(&format!("{base}_{source_pk}"))
                        });
                        add_foreign_key(&mut models, &rel.model, &fk, source, &source_pk);
                        Association::direct(
                            &rel.name,
                            rel.kind,
                            source,
                            &rel.model,
                            fk,
                            rel.options.source_key.clone().unwrap_or(source_pk),
                        )
                    }
                    RelationshipKind::BelongsToMany => {
                        let through = rel.options.through.clone().ok_or_else(|| {
                            DefinitionError(format!(
                                "relationship `{source}.{}`: belongsToMany needs `through`",
                                rel.name
                            ))
                        })?;
                        let source_pk = models[source].primary_key.clone();
                        let target_pk = models[&rel.model].primary_key.clone();
                        // Sequelize's defaults: the source's and the target's
                        // singular names with their keys
                        let fk = rel.options.foreign_key.clone().unwrap_or_else(|| {
                            sequelize_camelize(&format!("{}_{source_pk}", singularize(source)))
                        });
                        let other = rel.options.other_key.clone().unwrap_or_else(|| {
                            let base = if &rel.model == source {
                                singularize(&rel.name)
                            } else {
                                singularize(&rel.model)
                            };
                            sequelize_camelize(&format!("{base}_{target_pk}"))
                        });
                        let through_model = models.contains_key(&through);
                        let join = if through_model {
                            add_foreign_key(&mut models, &through, &fk, source, &source_pk);
                            add_foreign_key(&mut models, &through, &other, &rel.model, &target_pk);
                            join_model_keys(models.get_mut(&through).expect("join"), &fk, &other);
                            None
                        } else {
                            Some(JoinTable {
                                table: through.clone(),
                                schema: models[source].schema.clone(),
                                timestamps: Some(("createdAt".into(), "updatedAt".into())),
                                entity: None,
                            })
                        };
                        Association {
                            name: rel.name.clone(),
                            kind: rel.kind,
                            source: source.clone(),
                            target: rel.model.clone(),
                            foreign_key: fk,
                            source_key: rel.options.source_key.clone().unwrap_or(source_pk),
                            other_key: Some(other),
                            target_key: Some(rel.options.target_key.clone().unwrap_or(target_pk)),
                            through: Some(through),
                            through_model,
                            join,
                        }
                    }
                };
                models
                    .get_mut(source)
                    .expect("source exists")
                    .associations
                    .insert(rel.name.clone(), assoc);
            }
        }
        // side tables, after the foreign keys (their fields come last)
        for m in models.values_mut() {
            let sides = m.definition.options.sides.clone();
            for (name, def) in &sides {
                crate::side::attach(m, crate::side::SideTable::from_definition(name, def))?;
            }
        }
        let mut registry = Registry {
            models,
            cache: None,
            plugins: Default::default(),
            write_hooks: Default::default(),
        };
        crate::side::validate(&registry)?;
        registry.attach_tables();
        Ok(registry)
    }

    /// gqlize `writableForeignKeys`: make every plain foreign key client
    /// writable, unless it is also a primary key or is marked
    /// `writable: false`.
    pub fn writable_foreign_keys(&mut self) {
        for m in self.models.values_mut() {
            for f in m.fields.values_mut() {
                if f.foreign_key && !f.primary_key && f.writable != Some(false) {
                    f.writable = Some(true);
                }
            }
        }
    }

    pub fn model(&self, name: &str) -> Option<&Model> {
        self.models.get(name)
    }

    /// Refuse a backend some model cannot run on: PostGIS geometry columns
    /// (`GEOMETRY`) need Postgres. Call it where the registry meets its
    /// connection; the entities refuse such reads and writes themselves too.
    pub fn check_backend(&self, backend: crate::adapter::Backend) -> Result<(), DefinitionError> {
        if backend == crate::adapter::Backend::Postgres {
            return Ok(());
        }
        for m in self.models.values() {
            for f in m.fields.values() {
                if f.data_type.name.eq_ignore_ascii_case("GEOMETRY") {
                    return Err(DefinitionError(format!(
                        "`{}.{}` is a PostGIS geometry column: geometry columns need Postgres, not {}",
                        m.name,
                        f.name,
                        crate::geometry::backend_name(backend)
                    )));
                }
            }
        }
        Ok(())
    }

    /// Primary and foreign keys: the fields minted as global ids.
    pub fn global_keys(&self, model: &str) -> Vec<String> {
        self.models
            .get(model)
            .map(|m| {
                m.fields
                    .values()
                    .filter(|f| f.primary_key || f.foreign_key)
                    .map(|f| f.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
}

fn base_model(def: Definition) -> Model {
    let mut fields: IndexMap<String, FieldMeta> = IndexMap::new();
    let declared_pk = def
        .define
        .iter()
        .find(|(_, f)| f.primary_key)
        .map(|(n, _)| n.clone());
    if declared_pk.is_none() {
        fields.insert(
            "id".into(),
            FieldMeta {
                name: "id".into(),
                column: "id".into(),
                data_type: DataType::new("INTEGER"),
                primary_key: true,
                allow_null: false,
                auto_populated: true,
                default_value: None,
                foreign_key: false,
                foreign_target: None,
                description: None,
                writable: None,
                auto_increment: true,
                ddl_not_null: true,
                unique: false,
                deprecated: None,
                side: None,
            },
        );
    }
    for (name, f) in &def.define {
        fields.insert(name.clone(), field_meta(name, f));
    }
    if def.options.timestamps {
        // a timestamp declared as a field keeps its column (`field`)
        let stamp = |fields: &IndexMap<String, FieldMeta>, name: &str| {
            let mut t = timestamp(name);
            if let Some(f) = fields.get(name) {
                t.column = f.column.clone();
            }
            t
        };
        for name in ["createdAt", "updatedAt"] {
            let t = stamp(&fields, name);
            fields.insert(name.into(), t);
        }
        if def.options.paranoid {
            // gqlize quirk: Sequelize's deletedAt attribute is not
            // `allowNull: true`, so the field is `GQLTDate!` on the wire
            let mut deleted = stamp(&fields, "deletedAt");
            deleted.ddl_not_null = false;
            fields.insert("deletedAt".into(), deleted);
        }
    }
    let version = def
        .options
        .version
        .as_ref()
        .and_then(|v| v.field())
        .map(str::to_string);
    if let Some(v) = &version {
        // Sequelize's version attribute: an integer starting at 0
        let f = fields.entry(v.clone()).or_insert_with(|| FieldMeta {
            name: v.clone(),
            column: v.clone(),
            data_type: DataType::new("INTEGER"),
            primary_key: false,
            allow_null: false,
            auto_populated: true,
            default_value: Some(serde_json::json!(0)),
            foreign_key: false,
            foreign_target: None,
            description: None,
            writable: None,
            auto_increment: false,
            ddl_not_null: true,
            unique: false,
            deprecated: None,
            side: None,
        });
        f.auto_populated = true;
    }
    let table = def.options.table_name.clone().unwrap_or_else(|| {
        if def.options.freeze_table_name {
            def.name.clone()
        } else {
            pluralize(&def.name)
        }
    });
    let primary_key = declared_pk.unwrap_or_else(|| "id".into());
    Model {
        name: def.name.clone(),
        table,
        schema: def.options.schema.clone(),
        version,
        primary_keys: vec![primary_key.clone()],
        primary_key,
        definition: def,
        fields,
        associations: IndexMap::new(),
        entity: None,
        methods: Methods::default(),
        sides: IndexMap::new(),
    }
}

pub(crate) fn field_meta(name: &str, f: &FieldDefinition) -> FieldMeta {
    FieldMeta {
        name: name.into(),
        column: f.field.clone().unwrap_or_else(|| name.into()),
        data_type: f.data_type.clone(),
        primary_key: f.primary_key,
        allow_null: f.allow_null == Some(true),
        // every DATE / DATEONLY counts (Sequelize's `_isChanged` types)
        auto_populated: f.auto_increment
            || f.default_value.is_some()
            || matches!(f.data_type.name.as_str(), "DATE" | "DATEONLY"),
        default_value: f.default_value.clone(),
        foreign_key: false,
        foreign_target: None,
        description: f.description.clone().or_else(|| f.comment.clone()),
        writable: f.writable,
        auto_increment: f.auto_increment,
        ddl_not_null: f.allow_null == Some(false),
        unique: matches!(&f.unique, Some(v) if v.as_bool() != Some(false) && !v.is_null()),
        deprecated: f.deprecated.clone(),
        side: None,
    }
}

fn timestamp(name: &str) -> FieldMeta {
    FieldMeta {
        name: name.into(),
        column: name.into(),
        data_type: DataType::new("DATE"),
        primary_key: false,
        allow_null: false,
        // Sequelize fills these itself
        auto_populated: true,
        default_value: None,
        foreign_key: false,
        foreign_target: None,
        description: None,
        writable: None,
        auto_increment: false,
        ddl_not_null: true,
        unique: false,
        deprecated: None,
        side: None,
    }
}

/// Sequelize on a registered through model: an auto-generated `id` is
/// dropped and the two join keys become the (non-null) primary key.
fn join_model_keys(m: &mut Model, fk: &str, other: &str) {
    let auto_id = m
        .fields
        .get("id")
        .is_some_and(|f| f.primary_key && f.auto_increment)
        && !m.definition.define.contains_key("id");
    if !auto_id {
        return;
    }
    m.fields.shift_remove("id");
    for k in [fk, other] {
        if let Some(f) = m.fields.get_mut(k) {
            f.primary_key = true;
            f.allow_null = false;
            f.ddl_not_null = true;
        }
    }
    m.primary_key = fk.to_string();
    m.primary_keys = vec![fk.to_string(), other.to_string()];
}

/// Add (or mark) a foreign key column on `model`, referencing `target`.
fn add_foreign_key(
    models: &mut IndexMap<String, Model>,
    model: &str,
    fk: &str,
    target: &str,
    target_key: &str,
) {
    let key_type = models[target]
        .fields
        .get(target_key)
        .map(|f| f.data_type.clone())
        .unwrap_or_else(|| DataType::new("INTEGER"));
    let m = models.get_mut(model).expect("model exists");
    match m.fields.get_mut(fk) {
        Some(existing) => {
            existing.foreign_key = true;
            existing
                .foreign_target
                .get_or_insert_with(|| target.to_string());
        }
        None => {
            m.fields.insert(
                fk.to_string(),
                FieldMeta {
                    name: fk.to_string(),
                    column: fk.to_string(),
                    data_type: key_type,
                    primary_key: false,
                    allow_null: true,
                    auto_populated: false,
                    default_value: None,
                    foreign_key: true,
                    foreign_target: Some(target.to_string()),
                    description: None,
                    writable: None,
                    auto_increment: false,
                    ddl_not_null: false,
                    unique: false,
                    deprecated: None,
                    side: None,
                },
            );
        }
    }
}

/// Sequelize's default key name: `camelCase(name + "_" + key)`, so `item` +
/// `id` is `itemId` and `Item` + `id` is `itemId`.
/// Sequelize `Utils.camelize`: `-`, `_` and spaces removed, the character
/// after each run upper-cased (`Project_id` → `ProjectId`).
pub fn sequelize_camelize(s: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for c in s.trim().chars() {
        if c == '-' || c == '_' || c.is_whitespace() {
            upper = true;
        } else if upper {
            out.extend(c.to_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// The common rules of the `inflection` package's `singularize`, which
/// Sequelize uses for default key names.
pub fn singularize(word: &str) -> String {
    let lower = word.to_lowercase();
    let uncountable = [
        "equipment",
        "information",
        "rice",
        "money",
        "species",
        "series",
        "fish",
        "sheep",
        "data",
        "news",
    ];
    if uncountable.contains(&lower.as_str()) {
        return word.to_string();
    }
    let strip = |n: usize, add: &str| format!("{}{add}", &word[..word.len() - n]);
    if lower.ends_with("ies") && word.len() > 3 {
        return strip(3, "y");
    }
    if lower.ends_with("sses")
        || lower.ends_with("shes")
        || lower.ends_with("ches")
        || lower.ends_with("xes")
        || lower.ends_with("zes")
    {
        return strip(2, "");
    }
    if lower.ends_with("ss") || lower.ends_with("us") || lower.ends_with("is") {
        return word.to_string();
    }
    if lower.ends_with('s') && word.len() > 1 {
        return strip(1, "");
    }
    word.to_string()
}

/// `item` → `Item`: what gqlize's `capitalize` does (first character only).
pub fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Sequelize's table name for a model (its `inflection.pluralize`), for the
/// common English cases. Not visible on the wire; it only matters when the
/// database is shared with a gqlize deployment. Set `tableName` otherwise.
fn pluralize(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.ends_with('s')
        || lower.ends_with('x')
        || lower.ends_with("ch")
        || lower.ends_with("sh")
    {
        format!("{name}es")
    } else if lower.ends_with('y')
        && !matches!(
            lower.chars().rev().nth(1),
            Some('a' | 'e' | 'i' | 'o' | 'u')
        )
    {
        format!("{}ies", &name[..name.len() - 1])
    } else {
        format!("{name}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_key_names() {
        assert_eq!(sequelize_camelize("item_id"), "itemId");
        assert_eq!(sequelize_camelize("Project_id"), "ProjectId");
        assert_eq!(singularize("books"), "book");
        assert_eq!(singularize("categories"), "category");
        assert_eq!(singularize("Project"), "Project");
        assert_eq!(pluralize("Item"), "Items");
        assert_eq!(pluralize("Category"), "Categories");
        assert_eq!(pluralize("Box"), "Boxes");
        assert_eq!(capitalize("hasManyTasks"), "HasManyTasks");
    }
}
