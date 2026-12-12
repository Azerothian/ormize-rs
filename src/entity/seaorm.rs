//! SeaORM entities as gqlize models (Rust-first).
//!
//! You write SeaORM entities and describe the gqlize side of each with
//! [`model`]: its gqlize name, its relationships (by SeaORM relation), and
//! extras (comments, ignored fields, renames). The gqlize definition the
//! schema is built from is derived from the entity:
//!
//! - fields come from the entity's columns, in declaration order; a field's
//!   gqlize name is its column name in camelCase (`item_id` → `itemId`), or
//!   [`ModelBuilder::rename`];
//! - nullability, primary keys, auto-increment, defaults and uniqueness come
//!   from the column definitions;
//! - a `belongs_to` relationship marks its column a foreign key, as does the
//!   other side of a `has_many` / `has_one`.
//!
//! ```ignore
//! let models = Models::new()
//!     .model(model::<item::Entity>("Item").has_many("tasks", item::Relation::Task))
//!     .model(model::<task::Entity>("Task").belongs_to("item", task::Relation::Item));
//! ```
//!
//! At runtime every read and write goes through SeaORM's query API on the
//! entity (see [`DynEntity`]).

use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use indexmap::IndexMap;
use sea_orm::sea_query::{Order, SimpleExpr, TableRef};
use sea_orm::{
    ActiveModelBehavior, ActiveModelTrait, ColumnTrait, Condition, EntityTrait, IdenStatic,
    IntoActiveModel, Iterable, ModelTrait, PaginatorTrait, PrimaryKeyToColumn, PrimaryKeyTrait,
    QueryFilter, QueryOrder, QuerySelect, RelationDef, RelationTrait, RelationType, Schema,
};
use serde_json::{Map, Value};

use super::{camel_case, BoxFut, Db, DynEntity, EntityHandle, Find};
use crate::adapter::sea_orm::SeaRef;
use crate::adapter::Backend;
use crate::definition::{Comments, Definition, ModelOptions, RelationshipKind};
use crate::model::{Association, DefinitionError, FieldMeta, Model, Registry};
use crate::with_sea;
use crate::OrmError;

/// A SeaORM entity's operations. An entity with a PostGIS geometry column
/// runs through ormize's own sea-query statements instead
/// ([`crate::table::TableEntity`] over its columns): SeaORM's query API can
/// neither read nor write the column as GeoJSON.
///
/// On SQLite, an entity with a date or time column does too (`dated`):
/// SQLite compares dates as text, and SeaORM would bind a filter's date in
/// its driver's spelling for the value's type, not the one ormize stores
/// ([`crate::dates::sqlite_text`]).
struct Handle<E> {
    table: Option<crate::table::TableEntity>,
    dated: Option<crate::table::TableEntity>,
    _e: PhantomData<fn() -> E>,
}

impl<E> Handle<E>
where
    E: EntityTrait,
{
    fn new() -> Self {
        let has_geometry = E::Column::iter().any(|c| {
            crate::geometry::Geometry::from_column_type(c.def().get_column_type()).is_some()
        });
        let has_dates = E::Column::iter().any(|c| {
            use sea_orm::sea_query::ColumnType as T;
            matches!(
                c.def().get_column_type(),
                T::DateTime | T::Timestamp | T::TimestampWithTimeZone | T::Date | T::Time
            )
        });
        let table = || {
            let pks: Vec<String> = E::PrimaryKey::iter()
                .map(|p| p.into_column().as_str().to_string())
                .collect();
            let auto_increment = <E::PrimaryKey as PrimaryKeyTrait>::auto_increment();
            crate::table::TableEntity::new(
                E::default().table_name(),
                E::Column::iter()
                    .map(|c| {
                        let def = c.def();
                        let pk = pks.iter().any(|p| p == c.as_str());
                        crate::table::TableColumn {
                            name: c.as_str().to_string(),
                            ty: def.get_column_type().clone(),
                            primary_key: pk,
                            auto_increment: pk && auto_increment,
                            not_null: pk || !def.is_null(),
                            unique: def.is_unique(),
                        }
                    })
                    .collect(),
            )
            .with_schema(E::default().schema_name())
        };
        Handle {
            table: has_geometry.then(table),
            dated: (!has_geometry && has_dates).then(table),
            _e: PhantomData,
        }
    }

    /// The statements this entity runs through on `db`, if not SeaORM's
    /// (an entity still needs the SeaORM adapter).
    fn routed(&self, db: Db<'_>) -> Option<&crate::table::TableEntity> {
        self.table.as_ref().or(
            if db.backend() == Backend::Sqlite
                && crate::adapter::sea_orm::is_sea_orm(db.for_writes())
            {
                self.dated.as_ref()
            } else {
                None
            },
        )
    }

    fn column(name: &str) -> Result<E::Column, OrmError> {
        E::Column::iter()
            .find(|c| c.as_str() == name)
            .ok_or_else(|| {
                OrmError::msg(format!(
                    "{} has no column `{name}`",
                    E::default().table_name()
                ))
            })
    }
}

impl<E> DynEntity for Handle<E>
where
    E: EntityTrait + Sync,
    E::Model: Sync + IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelTrait<Entity = E> + ActiveModelBehavior + Send + Sync,
{
    fn table(&self) -> &str {
        E::default().table_name()
    }

    fn find<'a>(
        &'a self,
        db: Db<'a>,
        q: Find,
    ) -> BoxFut<'a, Result<Vec<Map<String, Value>>, OrmError>> {
        if let Some(t) = self.routed(db) {
            return t.find(db, q);
        }
        Box::pin(async move {
            let mut select = E::find().filter(q.condition);
            for (col, desc) in &q.order {
                let c = Self::column(col)?;
                select = select.order_by(c, if *desc { Order::Desc } else { Order::Asc });
            }
            if let Some(l) = q.limit {
                select = select.limit(l);
            }
            if let Some(o) = q.offset {
                select = select.offset(o);
            }
            let r = SeaRef::of(db.for_reads()).await?;
            let models = with_sea!(r, |c| select.all(c).await)?;
            r.finish().await?;
            Ok(models.iter().map(model_json::<E>).collect())
        })
    }

    fn columns(&self) -> Vec<crate::adapter::ColumnSpec> {
        E::Column::iter()
            .map(|c| {
                crate::adapter::ColumnSpec::new(
                    c.as_str(),
                    crate::geometry::decode_type(c.def().get_column_type()),
                )
            })
            .collect()
    }

    fn count<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>> {
        if let Some(t) = self.routed(db) {
            return t.count(db, condition);
        }
        Box::pin(async move {
            let r = SeaRef::of(db.for_reads()).await?;
            let n = with_sea!(r, |c| E::find().filter(condition).count(c).await)?;
            r.finish().await?;
            Ok(n)
        })
    }

    fn insert<'a>(
        &'a self,
        db: Db<'a>,
        values: Map<String, Value>,
    ) -> BoxFut<'a, Result<Map<String, Value>, OrmError>> {
        if let Some(t) = self.routed(db) {
            return t.insert(db, values);
        }
        Box::pin(async move {
            let mut am = <E::ActiveModel as ActiveModelTrait>::default();
            for (col, v) in values {
                let c = Self::column(&col)?;
                set_column(&mut am, c, &v)?;
            }
            let r = SeaRef::of(db.for_writes()).await?;
            let model = with_sea!(r, |c| am.insert(c).await)?;
            r.finish().await?;
            Ok(model_json::<E>(&model))
        })
    }

    fn update<'a>(
        &'a self,
        db: Db<'a>,
        values: Map<String, Value>,
        condition: Condition,
    ) -> BoxFut<'a, Result<u64, OrmError>> {
        if let Some(t) = self.routed(db) {
            return t.update(db, values, condition);
        }
        Box::pin(async move {
            if values.is_empty() {
                return Ok(0);
            }
            let mut q = E::update_many().filter(condition);
            for (col, v) in values {
                let c = Self::column(&col)?;
                q = q.col_expr(
                    c,
                    SimpleExpr::from(crate::convert::to_db_value(c.def().get_column_type(), &v)?),
                );
            }
            let r = SeaRef::of(db.for_writes()).await?;
            let n = with_sea!(r, |c| q.exec(c).await)?.rows_affected;
            r.finish().await?;
            Ok(n)
        })
    }

    fn delete<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>> {
        if let Some(t) = self.routed(db) {
            return t.delete(db, condition);
        }
        Box::pin(async move {
            let r = SeaRef::of(db.for_writes()).await?;
            let n =
                with_sea!(r, |c| E::delete_many().filter(condition).exec(c).await)?.rows_affected;
            r.finish().await?;
            Ok(n)
        })
    }

    fn register_schema(&self, builder: sea_orm::SchemaBuilder) -> sea_orm::SchemaBuilder {
        builder.register(E::default())
    }

    fn create_table(&self, backend: Backend) -> sea_orm::sea_query::TableCreateStatement {
        Schema::new(backend.into()).create_table_from_entity(E::default())
    }
}

/// Set one column of an `ActiveModel` from JSON. The column type alone does
/// not say which Rust type the field is (a `timestamptz` column is a
/// `DateTimeWithTimeZone`, a `DateTimeUtc` or a `DateTimeLocal`), and
/// SeaORM's `ActiveModel::set` panics on any other variant: the value's
/// other spellings ([`crate::convert::flavours`]) are tried in turn, and a
/// value none of them fit is an error, never a panic.
fn set_column<A: ActiveModelTrait>(
    am: &mut A,
    c: <A::Entity as EntityTrait>::Column,
    v: &Value,
) -> Result<(), OrmError> {
    let value = crate::convert::to_db_value(c.def().get_column_type(), v)?;
    let first = match am.try_set(c, value.clone()) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    for alt in crate::convert::flavours(&value) {
        if am.try_set(c, alt).is_ok() {
            return Ok(());
        }
    }
    Err(OrmError::msg(format!(
        "cannot store {v} in column `{}`: {first}",
        c.as_str()
    )))
}

/// A model as JSON, keyed by column name.
fn model_json<E: EntityTrait>(m: &E::Model) -> Map<String, Value> {
    let mut out = Map::new();
    for c in E::Column::iter() {
        out.insert(
            c.as_str().to_string(),
            crate::convert::from_db_value(m.get(c)),
        );
    }
    out
}

// ----- describing models ------------------------------------------------------

/// The gqlize side of one SeaORM entity. Build it with [`model`].
pub struct ModelBuilder<E> {
    name: String,
    relationships: Vec<(String, RelationshipKind, RelationDef)>,
    many_to_many: Vec<ManyToMany>,
    expose: crate::definition::Expose,
    methods: crate::model::Methods,
    class_comments: IndexMap<String, String>,
    class_deprecations: IndexMap<String, String>,
    instance_comments: IndexMap<String, String>,
    instance_deprecations: IndexMap<String, String>,
    where_ops_decl: IndexMap<String, Option<String>>,
    overrides: IndexMap<String, crate::definition::FieldOverride>,
    csv: Option<Value>,
    cache: Option<Value>,
    /// Relationship names in declaration order (gqlize's field order).
    order: Vec<String>,
    comment: Option<String>,
    comments: IndexMap<String, String>,
    filters: IndexMap<String, crate::definition::GlobalFilter>,
    deprecated: Option<String>,
    deprecations: IndexMap<String, String>,
    /// Column-level deprecations (gqlize `define[field].deprecated`).
    column_deprecations: IndexMap<String, String>,
    ignore: Vec<String>,
    renames: HashMap<String, String>,
    writable: Vec<String>,
    timestamps: Option<bool>,
    paranoid: bool,
    version: Option<String>,
    soft_delete: IndexMap<String, Value>,
    rls: Option<crate::rls::RlsOptions>,
    _e: PhantomData<fn() -> E>,
}

/// Describe `E` as the gqlize model `name`.
pub fn model<E: EntityTrait>(name: impl Into<String>) -> ModelBuilder<E> {
    ModelBuilder {
        name: name.into(),
        relationships: Vec::new(),
        comment: None,
        comments: IndexMap::new(),
        filters: IndexMap::new(),
        deprecated: None,
        deprecations: IndexMap::new(),
        column_deprecations: IndexMap::new(),
        ignore: Vec::new(),
        renames: HashMap::new(),
        writable: Vec::new(),
        many_to_many: Vec::new(),
        expose: Default::default(),
        methods: Default::default(),
        class_comments: IndexMap::new(),
        class_deprecations: IndexMap::new(),
        instance_comments: IndexMap::new(),
        instance_deprecations: IndexMap::new(),
        where_ops_decl: IndexMap::new(),
        overrides: IndexMap::new(),
        csv: None,
        cache: None,
        order: Vec::new(),
        timestamps: None,
        paranoid: false,
        version: None,
        soft_delete: IndexMap::new(),
        rls: None,
        _e: PhantomData,
    }
}

/// A `belongsToMany` declared through a junction entity.
#[derive(Clone)]
pub struct ManyToMany {
    pub name: String,
    /// junction → this model.
    pub to_source: RelationDef,
    /// junction → the target.
    pub to_target: RelationDef,
    pub junction: EntityHandle,
    /// The junction's `created_at` / `updated_at` columns (stamped on new links).
    pub timestamps: Option<(String, String)>,
}

impl<E: EntityTrait> ModelBuilder<E> {
    fn rel(mut self, name: &str, kind: RelationshipKind, rel: impl RelationTrait) -> Self {
        self.relationships.push((name.to_string(), kind, rel.def()));
        self.order.push(name.to_string());
        self
    }

    /// A gqlize `belongsToMany` through the junction entity `J`: `to_source`
    /// and `to_target` are `J`'s relations to this model and to the target.
    /// When `J` is itself a described model, the relationship is in through
    /// mode (gqlize `throughModel`: join rows on edges, `through` inputs).
    pub fn belongs_to_many<J>(
        mut self,
        name: &str,
        to_source: J::Relation,
        to_target: J::Relation,
    ) -> Self
    where
        J: EntityTrait + Sync,
        J::Model: Sync + IntoActiveModel<J::ActiveModel>,
        J::ActiveModel: ActiveModelTrait<Entity = J> + ActiveModelBehavior + Send + Sync,
    {
        let cols: Vec<String> = J::Column::iter().map(|c| c.as_str().to_string()).collect();
        let find = |n: &[&str]| {
            n.iter()
                .find(|x| cols.iter().any(|c| c == *x))
                .map(|x| x.to_string())
        };
        self.order.push(name.to_string());
        self.many_to_many.push(ManyToMany {
            name: name.to_string(),
            to_source: to_source.def(),
            to_target: to_target.def(),
            junction: EntityHandle(Arc::new(Handle::<J>::new())),
            timestamps: find(&["created_at", "createdAt"]).zip(find(&["updated_at", "updatedAt"])),
        });
        self
    }

    /// A gqlize `belongsTo`: this entity holds the foreign key.
    pub fn belongs_to(self, name: &str, rel: impl RelationTrait) -> Self {
        self.rel(name, RelationshipKind::BelongsTo, rel)
    }

    /// A gqlize `hasOne`: the target holds the foreign key.
    pub fn has_one(self, name: &str, rel: impl RelationTrait) -> Self {
        self.rel(name, RelationshipKind::HasOne, rel)
    }

    /// A gqlize `hasMany`.
    pub fn has_many(self, name: &str, rel: impl RelationTrait) -> Self {
        self.rel(name, RelationshipKind::HasMany, rel)
    }

    /// The model type's description.
    pub fn comment(mut self, text: impl Into<String>) -> Self {
        self.comment = Some(text.into());
        self
    }

    /// A field's or relationship's description (gqlize `comments.fields`).
    pub fn field_comment(mut self, field: &str, text: impl Into<String>) -> Self {
        self.comments.insert(field.to_string(), text.into());
        self
    }

    /// A global filter (gqlize `options.filters`): `where` applies to every
    /// read, update and delete, or to `operations` (`read` / `update` /
    /// `delete`) only.
    pub fn filter(
        mut self,
        name: &str,
        where_: serde_json::Value,
        operations: Option<&[&str]>,
    ) -> Self {
        self.filters.insert(
            name.to_string(),
            crate::definition::GlobalFilter {
                where_,
                operations: operations.map(|o| o.iter().map(|s| s.to_string()).collect()),
            },
        );
        self
    }

    /// Expose a class method (gqlize `expose.classMethods.<target>` and
    /// `classMethods`): `target` is `"query"` or `"mutations"`; `f` is the
    /// implementation.
    pub fn class_method<F, Fut>(
        mut self,
        target: &str,
        name: &str,
        decl: crate::definition::ExposedMethod,
        f: F,
    ) -> Self
    where
        F: Fn(crate::model::MethodCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, crate::OrmError>> + Send + 'static,
    {
        let t = if target == "mutations" {
            &mut self.expose.class_methods.mutations
        } else {
            &mut self.expose.class_methods.query
        };
        t.insert(name.to_string(), decl);
        self.methods
            .class
            .insert(name.to_string(), crate::model::method_fn(f));
        self
    }

    /// Expose an instance method as a query field on the model type
    /// (gqlize `expose.instanceMethods.query` and `instanceMethods`).
    pub fn instance_method<F, Fut>(
        mut self,
        name: &str,
        decl: crate::definition::ExposedMethod,
        f: F,
    ) -> Self
    where
        F: Fn(crate::model::MethodCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, crate::OrmError>> + Send + 'static,
    {
        self.expose
            .instance_methods
            .query
            .insert(name.to_string(), decl);
        self.methods
            .instance
            .insert(name.to_string(), crate::model::method_fn(f));
        self
    }

    /// A custom `where` operator (gqlize `whereOperators`): `name` takes a
    /// value of GraphQL type `ty` (`None`: `Boolean`) and `f` turns it into a
    /// portable `where` on this model.
    pub fn where_operator<F>(mut self, name: &str, ty: Option<&str>, f: F) -> Self
    where
        F: Fn(&Value) -> Result<Value, crate::OrmError> + Send + Sync + 'static,
    {
        self.where_ops_decl
            .insert(name.to_string(), ty.map(|t| t.to_string()));
        self.methods
            .where_operators
            .insert(name.to_string(), Arc::new(f));
        self
    }

    /// A Sequelize-style model hook (gqlize `hooks.<name>`: `beforeCreate`,
    /// `afterCreate`, `beforeUpdate`, `afterUpdate`, `beforeSave`,
    /// `afterSave`, `beforeValidate`, `afterValidate`, `beforeDestroy`,
    /// `afterDestroy`, `beforeRestore`, `afterRestore`): `f` changes the row
    /// in place, or fails the write.
    pub fn hook<F>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(&mut Value) -> Result<(), crate::OrmError> + Send + Sync + 'static,
    {
        self.methods
            .hooks
            .entry(name.to_string())
            .or_default()
            .push(Arc::new(f));
        self
    }

    /// An async write hook inside each of this model's row writes'
    /// transactions ([`crate::hook`]).
    pub fn write_hook(mut self, hook: Arc<dyn crate::hook::WriteHook>) -> Self {
        self.methods.write_hooks.push(hook);
        self
    }

    /// Override a field (gqlize `override.<field>`): its GraphQL type
    /// (`"String"`), description, and optional `output` / `input` closures.
    pub fn override_field(
        mut self,
        field: &str,
        ty: &str,
        description: Option<&str>,
        output: Option<crate::model::OverrideOutputFn>,
        input: Option<crate::model::OverrideInputFn>,
    ) -> Self {
        self.overrides.insert(
            field.to_string(),
            crate::definition::FieldOverride {
                type_: Some(crate::definition::GqlType {
                    sdl: ty.to_string(),
                }),
                input_type: None,
                description: description.map(str::to_string),
            },
        );
        if let Some(o) = output {
            self.methods.override_output.insert(field.to_string(), o);
        }
        if let Some(i) = input {
            self.methods.override_input.insert(field.to_string(), i);
        }
        self
    }

    /// Opt this model out of CSV (gqlize `csv: false`).
    pub fn csv_off(mut self) -> Self {
        self.csv = Some(Value::Bool(false));
        self
    }

    /// Keep this model out of the read cache (gqlize `cache: false`).
    pub fn cache_off(mut self) -> Self {
        self.cache = Some(Value::Bool(false));
        self
    }

    /// This model's read-cache TTL (gqlize `cache: {ttl}`).
    pub fn cache_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.cache = Some(serde_json::json!({ "ttl": ttl.as_millis() as u64 }));
        self
    }

    /// This model's CSV limits (gqlize `csv: {maxRows, maxBytes}`).
    pub fn csv_limits(mut self, max_rows: usize, max_bytes: usize) -> Self {
        self.csv = Some(serde_json::json!({ "maxRows": max_rows, "maxBytes": max_bytes }));
        self
    }

    /// gqlize's `definition.before` (see [`crate::model::HookCall`]).
    pub fn before<F>(mut self, f: F) -> Self
    where
        F: Fn(crate::model::HookCall) -> Result<Value, crate::OrmError> + Send + Sync + 'static,
    {
        self.methods.before = Some(Arc::new(f));
        self
    }

    /// gqlize's `definition.after`.
    pub fn after<F>(mut self, f: F) -> Self
    where
        F: Fn(crate::model::HookCall) -> Result<Value, crate::OrmError> + Send + Sync + 'static,
    {
        self.methods.after = Some(Arc::new(f));
        self
    }

    /// An instance-method transform (gqlize `expose.instanceMethods.mutations`,
    /// offered as the `apply` argument of create and update).
    pub fn transform<F>(mut self, name: &str, decl: crate::definition::ExposedMethod, f: F) -> Self
    where
        F: Fn(crate::model::TransformCall) -> Result<Value, crate::OrmError>
            + Send
            + Sync
            + 'static,
    {
        self.expose
            .instance_methods
            .mutations
            .insert(name.to_string(), decl);
        self.methods
            .transforms
            .insert(name.to_string(), Arc::new(f));
        self
    }

    /// A transform's description (gqlize `comments.instanceMethods`).
    pub fn instance_method_comment(mut self, name: &str, text: impl Into<String>) -> Self {
        self.instance_comments.insert(name.to_string(), text.into());
        self
    }

    /// Deprecate a transform (gqlize `deprecations.instanceMethods`).
    pub fn instance_method_deprecated(mut self, name: &str, reason: impl Into<String>) -> Self {
        self.instance_deprecations
            .insert(name.to_string(), reason.into());
        self
    }

    /// An exposed instance method's `orderBy` function: given the direction
    /// (descending?), the order entries it stands for.
    /// An exposed instance method's `input`: reshapes a root list's query
    /// (`{where, limit, offset}`) whenever the method is selected.
    pub fn method_input<F>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(crate::model::MethodInputCall) -> Result<Value, crate::OrmError>
            + Send
            + Sync
            + 'static,
    {
        self.methods.inputs.insert(name.to_string(), Arc::new(f));
        self
    }

    pub fn method_order_by<F>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(bool) -> Vec<(String, bool)> + Send + Sync + 'static,
    {
        self.methods.order_by.insert(name.to_string(), Arc::new(f));
        self
    }

    /// An exposed instance method's `where.resolve`: the operator object
    /// given for the method → a portable `where`.
    pub fn method_where<F>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(&Value) -> Result<Value, crate::OrmError> + Send + Sync + 'static,
    {
        self.methods
            .where_operators
            .insert(name.to_string(), Arc::new(f));
        self
    }

    /// A class method's description (gqlize `comments.classMethods`).
    pub fn class_method_comment(mut self, name: &str, text: impl Into<String>) -> Self {
        self.class_comments.insert(name.to_string(), text.into());
        self
    }

    /// Deprecate a class method (gqlize `deprecations.classMethods`).
    pub fn class_method_deprecated(mut self, name: &str, reason: impl Into<String>) -> Self {
        self.class_deprecations
            .insert(name.to_string(), reason.into());
        self
    }

    /// Deprecate the model (its `QueryModels` / `MutationModels` fields;
    /// gqlize `definition.deprecated`).
    pub fn deprecated(mut self, reason: impl Into<String>) -> Self {
        self.deprecated = Some(reason.into());
        self
    }

    /// Deprecate a column where it is declared (gqlize
    /// `define[field].deprecated`); [`Self::field_deprecated`] wins over it.
    pub fn column_deprecated(mut self, field: &str, reason: impl Into<String>) -> Self {
        self.column_deprecations
            .insert(field.to_string(), reason.into());
        self
    }

    /// Deprecate a field or relationship (gqlize `deprecations.fields`).
    pub fn field_deprecated(mut self, field: &str, reason: impl Into<String>) -> Self {
        self.deprecations.insert(field.to_string(), reason.into());
        self
    }

    /// Leave a field out of every generated type (gqlize `ignoreFields`).
    pub fn ignore(mut self, field: &str) -> Self {
        self.ignore.push(field.to_string());
        self
    }

    /// The gqlize name of a column (default: the column name in camelCase).
    pub fn rename(mut self, column: &str, field: &str) -> Self {
        self.renames.insert(column.to_string(), field.to_string());
        self
    }

    /// Let clients write a primary or foreign key (gqlize `writable: true`).
    pub fn writable(mut self, field: &str) -> Self {
        self.writable.push(field.to_string());
        self
    }

    /// Whether `createdAt` / `updatedAt` columns are managed (default: yes,
    /// when the entity has them).
    pub fn timestamps(mut self, on: bool) -> Self {
        self.timestamps = Some(on);
        self
    }

    /// Soft delete through a `deletedAt` column (gqlize `paranoid`).
    pub fn paranoid(mut self) -> Self {
        self.paranoid = true;
        self
    }

    /// Another soft-delete column, set with `deletedAt` and cleared with it:
    /// see [`crate::definition::ModelOptions::soft_delete`].
    pub fn soft_delete_column(mut self, field: &str, value: Value) -> Self {
        self.soft_delete.insert(field.to_string(), value);
        self
    }

    /// Optimistic locking on the integer field `field` (Sequelize's
    /// `version`): see [`crate::definition::ModelOptions::version`].
    pub fn version(mut self, field: &str) -> Self {
        self.version = Some(field.to_string());
        self
    }

    /// Postgres row-level security policies (gqlize `options.rls`), for
    /// [`crate::rls::generate_rls_sql`].
    pub fn rls(mut self, rls: crate::rls::RlsOptions) -> Self {
        self.rls = Some(rls);
        self
    }
}

trait Entry: Send + Sync {
    fn base(&self) -> Result<Model, DefinitionError>;
    fn relationships(&self) -> &[(String, RelationshipKind, RelationDef)];
    fn many_to_many(&self) -> &[ManyToMany];
    fn order(&self) -> &[String];
    fn name(&self) -> &str;
}

impl<E> Entry for ModelBuilder<E>
where
    E: EntityTrait + Sync,
    E::Model: Sync + IntoActiveModel<E::ActiveModel>,
    E::ActiveModel: ActiveModelTrait<Entity = E> + ActiveModelBehavior + Send + Sync,
{
    fn name(&self) -> &str {
        &self.name
    }

    fn relationships(&self) -> &[(String, RelationshipKind, RelationDef)] {
        &self.relationships
    }

    fn many_to_many(&self) -> &[ManyToMany] {
        &self.many_to_many
    }

    fn order(&self) -> &[String] {
        &self.order
    }

    fn base(&self) -> Result<Model, DefinitionError> {
        let pks: Vec<String> = E::PrimaryKey::iter()
            .map(|p| p.into_column().as_str().to_string())
            .collect();
        if pks.is_empty() {
            return Err(DefinitionError(format!(
                "model `{}`: `{}` has no primary key",
                self.name,
                E::default().table_name(),
            )));
        }
        let auto_increment = <E::PrimaryKey as PrimaryKeyTrait>::auto_increment();
        let mut fields = IndexMap::new();
        let mut primary_key = String::new();
        let mut primary_keys = Vec::new();
        for c in E::Column::iter() {
            let column = c.as_str().to_string();
            let name = self
                .renames
                .get(&column)
                .cloned()
                .unwrap_or_else(|| camel_case(&column));
            let def = c.def();
            let data_type = crate::convert::data_type(def.get_column_type());
            let is_pk = pks.contains(&column);
            if is_pk {
                if pks[0] == column {
                    primary_key = name.clone();
                }
                primary_keys.push(name.clone());
            }
            let is_date = matches!(data_type.name.as_str(), "DATE" | "DATEONLY");
            fields.insert(
                name.clone(),
                FieldMeta {
                    name: name.clone(),
                    column: column.clone(),
                    data_type,
                    primary_key: is_pk,
                    allow_null: def.is_null(),
                    auto_populated: (is_pk && auto_increment)
                        || def.get_column_default().is_some()
                        || is_date,
                    default_value: None,
                    foreign_key: false,
                    foreign_target: None,
                    description: None,
                    writable: if self.writable.contains(&name) {
                        Some(true)
                    } else {
                        None
                    },
                    auto_increment: is_pk && auto_increment,
                    ddl_not_null: !def.is_null(),
                    unique: def.is_unique(),
                    deprecated: self.column_deprecations.get(&name).cloned(),
                },
            );
        }
        let has_timestamps = fields.contains_key("createdAt") && fields.contains_key("updatedAt");
        if self.paranoid {
            // gqlize quirk: deletedAt is `GQLTDate!` on the wire
            match fields.get_mut("deletedAt") {
                Some(d) => d.allow_null = false,
                None => {
                    return Err(DefinitionError(format!(
                        "model `{}` is paranoid but its entity has no `deletedAt` / `deleted_at` column",
                        self.name
                    )))
                }
            }
        }
        let definition = Definition {
            name: self.name.clone(),
            define: IndexMap::new(),
            options: ModelOptions {
                timestamps: self.timestamps.unwrap_or(has_timestamps),
                paranoid: self.paranoid,
                table_name: Some(E::default().table_name().to_string()),
                freeze_table_name: true,
                schema: E::default().schema_name().map(str::to_string),
                version: self
                    .version
                    .clone()
                    .map(crate::definition::VersionOption::Field),
                soft_delete: self.soft_delete.clone(),
                rls: self.rls.clone(),
                filters: self.filters.clone(),
                sides: IndexMap::new(),
            },
            relationships: Vec::new(),
            comment: self.comment.clone(),
            comments: Comments {
                fields: self.comments.clone(),
                class_methods: self.class_comments.clone(),
                instance_methods: self.instance_comments.clone(),
            },
            expose: self.expose.clone(),
            overrides: self.overrides.clone(),
            csv: self.csv.clone(),
            cache: self.cache.clone(),
            where_operators: self
                .where_ops_decl
                .keys()
                .map(|k| (k.clone(), Value::Bool(true)))
                .collect(),
            where_operator_types: self
                .where_ops_decl
                .iter()
                .filter_map(|(k, t)| {
                    t.as_ref()
                        .map(|t| (k.clone(), crate::definition::GqlType { sdl: t.clone() }))
                })
                .collect(),
            ignore_fields: self.ignore.clone(),
            deprecated: self.deprecated.clone(),
            deprecations: crate::definition::Deprecations {
                fields: self.deprecations.clone(),
                class_methods: self.class_deprecations.clone(),
                instance_methods: self.instance_deprecations.clone(),
            },
        };
        Ok(Model {
            name: self.name.clone(),
            table: E::default().table_name().to_string(),
            schema: E::default().schema_name().map(str::to_string),
            version: self.version.clone(),
            definition,
            fields,
            associations: IndexMap::new(),
            primary_key,
            primary_keys,
            entity: Some(EntityHandle(Arc::new(Handle::<E>::new()))),
            methods: self.methods.clone(),
            sides: IndexMap::new(),
        })
    }
}

/// Every gqlize model of an app, in order. The order is the order of the
/// generated schema's model fields.
#[derive(Default)]
pub struct Models {
    entries: Vec<Box<dyn Entry>>,
    extensions: crate::extend::ModelExtensions,
    writable_foreign_keys: bool,
    global_hooks: Vec<(String, GlobalHookFn)>,
    write_hooks: crate::hook::WriteHooks,
    cache: Option<Arc<crate::cache::ReadCache>>,
    plugins: crate::plugin::Plugins,
}

/// gqlize `globalHooks`: a hook for every model, handed the model's name.
pub type GlobalHookFn = Arc<dyn Fn(&str, &mut Value) -> Result<(), crate::OrmError> + Send + Sync>;

impl Models {
    pub fn new() -> Self {
        Self::default()
    }

    /// gqlize `options.cache`: answer finds and counts from a read cache
    /// (see [`crate::cache`]).
    pub fn cache(mut self, options: crate::cache::CacheOptions) -> Self {
        self.cache = Some(Arc::new(crate::cache::ReadCache::new(options)));
        self
    }

    /// Run the writes of the models `plugin` claims through it
    /// ([`crate::plugin::MutationPlugin`]).
    pub fn mutation_plugin(mut self, plugin: Arc<dyn crate::plugin::MutationPlugin>) -> Self {
        self.plugins.mutation = Some(plugin);
        self
    }

    /// gqlize `writableForeignKeys`: every plain foreign key is client
    /// writable (a key that is also a primary key stays guarded, and a field
    /// marked `writable: false` opts back out).
    pub fn writable_foreign_keys(mut self, on: bool) -> Self {
        self.writable_foreign_keys = on;
        self
    }

    /// gqlize `globalHooks`: `f` runs for every model's `name` hook, after
    /// the model's own hooks of that name, and is handed the model's name.
    pub fn global_hook<F>(mut self, name: &str, f: F) -> Self
    where
        F: Fn(&str, &mut Value) -> Result<(), crate::OrmError> + Send + Sync + 'static,
    {
        self.global_hooks.push((name.to_string(), Arc::new(f)));
        self
    }

    /// An async write hook for every model, inside each row write's
    /// transaction ([`crate::hook`]).
    pub fn write_hook(mut self, hook: Arc<dyn crate::hook::WriteHook>) -> Self {
        self.write_hooks.push(hook);
        self
    }

    pub fn model<E>(mut self, m: ModelBuilder<E>) -> Self
    where
        E: EntityTrait + Sync,
        E::Model: Sync + IntoActiveModel<E::ActiveModel>,
        E::ActiveModel: ActiveModelTrait<Entity = E> + ActiveModelBehavior + Send + Sync,
    {
        self.entries.push(Box::new(m));
        self
    }

    /// Extend any registered model (`model` name) with extra columns,
    /// relationships, hooks, methods, or field metadata. Multiple calls for
    /// the same model merge in order.
    ///
    /// Extensions are applied inside [`Self::registry`] right after base
    /// models and base relationships are resolved, and **before**
    /// `writable_foreign_keys` and `global_hooks` so extended FKs and columns
    /// automatically participate in both.
    pub fn extend<F>(mut self, model: impl Into<String>, f: F) -> Self
    where
        F: FnOnce(crate::extend::ModelExtension) -> crate::extend::ModelExtension,
    {
        self.extensions = self.extensions.extend(model, f);
        self
    }

    /// Merge a pre-built [`crate::extend::ModelExtensions`] bundle into this
    /// collection.
    pub fn with_extensions(mut self, ext: crate::extend::ModelExtensions) -> Self {
        self.extensions.merge(ext);
        self
    }

    /// The extensions registered on this [`Models`] collection (e.g. for
    /// [`crate::extend::ModelExtensions::apply_columns`] or
    /// [`crate::extend::ModelExtensions::alter_statements`]).
    pub fn extensions(&self) -> &crate::extend::ModelExtensions {
        &self.extensions
    }

    /// Derive the gqlize registry from the entities.
    pub fn registry(&self) -> Result<Registry, DefinitionError> {
        let mut models: IndexMap<String, Model> = IndexMap::new();
        for e in &self.entries {
            if models.contains_key(e.name()) {
                return Err(DefinitionError(format!(
                    "model `{}` is defined twice",
                    e.name()
                )));
            }
            let base = e.base()?;
            base.validate_soft_delete()?;
            base.definition
                .validate_filters()
                .map_err(DefinitionError)?;
            models.insert(e.name().to_string(), base);
        }
        let by_table: HashMap<String, String> = models
            .values()
            .map(|m| (m.table.clone(), m.name.clone()))
            .collect();
        let field_of =
            |models: &IndexMap<String, Model>, model: &str, column: &str| -> Option<String> {
                models[model]
                    .fields
                    .values()
                    .find(|f| f.column == column)
                    .map(|f| f.name.clone())
            };
        for e in &self.entries {
            let source = e.name().to_string();
            for (rel_name, kind, def) in e.relationships() {
                let target_table = table_name(&def.to_tbl);
                let target = by_table.get(&target_table).cloned().ok_or_else(|| {
                    DefinitionError(format!(
                        "relationship `{source}.{rel_name}` targets table `{target_table}`, which no registered model uses"
                    ))
                })?;
                let (from_col, to_col) = (identity(&def.from_col)?, identity(&def.to_col)?);
                let expect = |ok: bool, what: &str| {
                    if ok {
                        Ok(())
                    } else {
                        Err(DefinitionError(format!(
                            "relationship `{source}.{rel_name}` is not a SeaORM {what} relation"
                        )))
                    }
                };
                let assoc = match kind {
                    RelationshipKind::BelongsTo => {
                        expect(
                            def.rel_type == RelationType::HasOne && !def.is_owner,
                            "belongs_to",
                        )?;
                        let fk = field_of(&models, &source, &from_col).ok_or_else(|| {
                            DefinitionError(format!("`{source}` has no column `{from_col}`"))
                        })?;
                        let key = field_of(&models, &target, &to_col).ok_or_else(|| {
                            DefinitionError(format!("`{target}` has no column `{to_col}`"))
                        })?;
                        mark_fk(&mut models, &source, &fk, &target);
                        Association::direct(rel_name, *kind, &source, &target, fk, key)
                    }
                    RelationshipKind::HasOne | RelationshipKind::HasMany => {
                        let want = if *kind == RelationshipKind::HasMany {
                            RelationType::HasMany
                        } else {
                            RelationType::HasOne
                        };
                        expect(def.rel_type == want && def.is_owner, kind.as_str())?;
                        let key = field_of(&models, &source, &from_col).ok_or_else(|| {
                            DefinitionError(format!("`{source}` has no column `{from_col}`"))
                        })?;
                        let fk = field_of(&models, &target, &to_col).ok_or_else(|| {
                            DefinitionError(format!("`{target}` has no column `{to_col}`"))
                        })?;
                        mark_fk(&mut models, &target, &fk, &source);
                        Association::direct(rel_name, *kind, &source, &target, fk, key)
                    }
                    RelationshipKind::BelongsToMany => {
                        return Err(DefinitionError(format!(
                            "relationship `{source}.{rel_name}`: belongsToMany is not supported yet"
                        )))
                    }
                };
                // gqlize's include types read `definition.relationships`
                models
                    .get_mut(&source)
                    .expect("source")
                    .definition
                    .relationships
                    .push(crate::definition::Relationship {
                        kind: *kind,
                        model: target.clone(),
                        name: rel_name.clone(),
                        options: Default::default(),
                    });
                models
                    .get_mut(&source)
                    .expect("source")
                    .associations
                    .insert(rel_name.clone(), assoc);
            }
        }
        for e in &self.entries {
            let source = e.name().to_string();
            for mm in e.many_to_many() {
                let rel_name = &mm.name;
                let join_table = table_name(&mm.to_source.from_tbl);
                let target_table = table_name(&mm.to_target.to_tbl);
                let target = by_table.get(&target_table).cloned().ok_or_else(|| {
                    DefinitionError(format!(
                        "relationship `{source}.{rel_name}` targets table `{target_table}`, which no registered model uses"
                    ))
                })?;
                let fk_col = identity(&mm.to_source.from_col)?;
                let source_col = identity(&mm.to_source.to_col)?;
                let other_col = identity(&mm.to_target.from_col)?;
                let target_col = identity(&mm.to_target.to_col)?;
                let source_key = field_of(&models, &source, &source_col).ok_or_else(|| {
                    DefinitionError(format!("`{source}` has no column `{source_col}`"))
                })?;
                let target_key = field_of(&models, &target, &target_col).ok_or_else(|| {
                    DefinitionError(format!("`{target}` has no column `{target_col}`"))
                })?;
                let (through, through_model, join, fk, other) = match by_table.get(&join_table) {
                    Some(join_model) => {
                        let fk = field_of(&models, join_model, &fk_col).ok_or_else(|| {
                            DefinitionError(format!("`{join_model}` has no column `{fk_col}`"))
                        })?;
                        let other = field_of(&models, join_model, &other_col).ok_or_else(|| {
                            DefinitionError(format!("`{join_model}` has no column `{other_col}`"))
                        })?;
                        mark_fk(&mut models, join_model, &fk, &source);
                        mark_fk(&mut models, join_model, &other, &target);
                        (join_model.clone(), true, None, fk, other)
                    }
                    None => (
                        join_table.clone(),
                        false,
                        Some(crate::model::JoinTable {
                            table: join_table.clone(),
                            schema: models.get(&source).and_then(|m| m.schema.clone()),
                            timestamps: mm.timestamps.clone(),
                            entity: Some(mm.junction.clone()),
                        }),
                        fk_col.clone(),
                        other_col.clone(),
                    ),
                };
                let assoc = Association {
                    name: rel_name.clone(),
                    kind: RelationshipKind::BelongsToMany,
                    source: source.clone(),
                    target: target.clone(),
                    foreign_key: fk,
                    source_key,
                    other_key: Some(other),
                    target_key: Some(target_key),
                    through: Some(through.clone()),
                    through_model,
                    join,
                };
                let m = models.get_mut(&source).expect("source");
                m.definition
                    .relationships
                    .push(crate::definition::Relationship {
                        kind: RelationshipKind::BelongsToMany,
                        model: target.clone(),
                        name: rel_name.clone(),
                        options: crate::definition::RelationshipOptions {
                            through: Some(through),
                            ..Default::default()
                        },
                    });
                m.associations.insert(rel_name.clone(), assoc);
            }
        }
        // declaration order, whatever kind each relationship is
        for e in &self.entries {
            let order = e.order();
            let m = models.get_mut(e.name()).expect("model");
            let pos = |n: &str| order.iter().position(|x| x == n).unwrap_or(usize::MAX);
            m.associations.sort_by_key(|k, _| pos(k));
            m.definition.relationships.sort_by_key(|r| pos(&r.name));
        }
        let mut registry = Registry {
            models,
            cache: self.cache.clone(),
            plugins: self.plugins.clone(),
            write_hooks: self.write_hooks.clone(),
        };
        registry.attach_tables();
        if !self.extensions.is_empty() {
            registry.apply_extensions(&self.extensions)?;
        }
        if self.writable_foreign_keys {
            registry.writable_foreign_keys();
        }
        for (name, hook) in &self.global_hooks {
            for m in registry.models.values_mut() {
                let (hook, model) = (hook.clone(), m.name.clone());
                m.methods
                    .hooks
                    .entry(name.clone())
                    .or_default()
                    .push(Arc::new(move |v: &mut Value| hook(&model, v)));
            }
        }
        Ok(registry)
    }
}

fn mark_fk(models: &mut IndexMap<String, Model>, model: &str, field: &str, target: &str) {
    if let Some(f) = models.get_mut(model).and_then(|m| m.fields.get_mut(field)) {
        f.foreign_key = true;
        f.foreign_target.get_or_insert_with(|| target.to_string());
    }
}

fn table_name(t: &TableRef) -> String {
    match t {
        TableRef::Table(name, _) => name.1.to_string(),
        other => format!("{other:?}"),
    }
}

fn identity(i: &sea_orm::Identity) -> Result<String, DefinitionError> {
    match i {
        sea_orm::Identity::Unary(c) => Ok(c.to_string()),
        _ => Err(DefinitionError(
            "gqlize relationships need single-column keys".into(),
        )),
    }
}
