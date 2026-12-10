//! gqlize-style model definitions.
//!
//! The same shape gqlize's `Definition` has, so a gqlize model file translates
//! field for field, and the conformance fixtures (plain JSON) are read by the
//! real gqlize and by this crate alike. Column types are Sequelize `DataTypes`
//! names: `"STRING"`, or `["DECIMAL", 10, 2]` for a parameterised one.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One model.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Definition {
    /// The read cache for this model: `false` opts out, `{"ttl": ms}`
    /// overrides the instance TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<Value>,
    /// The model's name: the GraphQL type name, and the prefix of every type
    /// generated for it.
    pub name: String,
    /// Columns, in order. Order matters: it is the field order of every type
    /// generated from them.
    #[serde(default)]
    pub define: IndexMap<String, FieldDefinition>,
    #[serde(default)]
    pub options: ModelOptions,
    #[serde(default)]
    pub relationships: Vec<Relationship>,
    /// The model type's description.
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub comments: Comments,
    /// Columns left out of every generated type.
    #[serde(default)]
    pub ignore_fields: Vec<String>,
    /// Deprecates the model's `QueryModels` / `MutationModels` fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<String>,
    /// Deprecation reasons kept apart from the declarations (win over a
    /// declaration's own `deprecated`).
    #[serde(default)]
    pub deprecations: Deprecations,
    /// Methods exposed through a projection (gqlize `expose`); their
    /// implementations are Rust closures on the model
    /// ([`crate::model::Methods`]).
    #[serde(default)]
    pub expose: Expose,
    /// Custom `where` operators, by name (gqlize `whereOperators`); only
    /// the names are read here, the implementations are Rust closures on the
    /// model ([`crate::model::Methods::where_operators`]).
    #[serde(default)]
    pub where_operators: IndexMap<String, Value>,
    /// The GraphQL input type each operator takes (default `Boolean`).
    #[serde(default)]
    pub where_operator_types: IndexMap<String, GqlType>,
    /// Per-field overrides (gqlize `override`): the GraphQL types and
    /// description; the `input` / `output` functions are Rust closures on the
    /// model ([`crate::model::Methods`]).
    #[serde(default, rename = "override")]
    pub overrides: IndexMap<String, FieldOverride>,
    /// CSV for this model: `false` opts out, an object (`maxRows`,
    /// `maxBytes`) overrides the instance's limits (gqlize `csv`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub csv: Option<Value>,
}

/// One field's override (the data half).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldOverride {
    /// The output type (a GraphQL type over the built-in scalars).
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub type_: Option<GqlType>,
    /// The input type (default: `type`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_type: Option<GqlType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// gqlize `definition.expose`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Expose {
    #[serde(default)]
    pub class_methods: ExposeTargets,
    #[serde(default)]
    pub instance_methods: ExposeTargets,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExposeTargets {
    #[serde(default)]
    pub query: IndexMap<String, ExposedMethod>,
    #[serde(default)]
    pub mutations: IndexMap<String, ExposedMethod>,
}

/// One exposed method's declaration (gqlize `ExposedMethod`, the data half).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExposedMethod {
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub type_: Option<MethodType>,
    #[serde(default)]
    pub args: IndexMap<String, MethodArg>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<String>,
    /// Makes the method sortable: the columns it sorts by (`["lastName",
    /// "firstName"]`), or a function (an implementation closure on the
    /// model, [`crate::model::Methods::order_by`]).
    #[serde(rename = "orderBy", default, skip_serializing_if = "Option::is_none")]
    pub order_by: Option<Value>,
    /// Makes the method filterable: a column it filters through (`"name"`),
    /// or `{type, operators}` resolved by a `where` operator closure of the
    /// method's name.
    #[serde(rename = "where", default, skip_serializing_if = "Option::is_none")]
    pub where_: Option<Value>,
    /// Columns the method reads, loaded whenever it is selected (`"*"`: every
    /// column; gqlize narrows a read to the selected columns otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<Value>,
    /// Relations the method reads (`{"item": {}}`): loaded onto the row it
    /// is handed, under the relation's name, when a root list selects it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Value>,
}

impl ExposedMethod {
    /// A method returning `ty`.
    pub fn returns(ty: MethodType) -> Self {
        ExposedMethod {
            type_: Some(ty),
            ..Default::default()
        }
    }
    pub fn arg(mut self, name: &str, ty: &str) -> Self {
        self.args.insert(
            name.to_string(),
            MethodArg {
                type_: MethodType::gql(ty),
                description: None,
            },
        );
        self
    }
    pub fn deprecated(mut self, reason: impl Into<String>) -> Self {
        self.deprecated = Some(reason.into());
        self
    }
}

/// A method's or argument's GraphQL type: a model's type by name (`"Task"`,
/// `"Task[]"` for a list), or a GraphQL type over the built-in scalars
/// (`{"$type": "[Int!]"}` in JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MethodType {
    Model(String),
    Gql(GqlType),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GqlType {
    #[serde(rename = "$type")]
    pub sdl: String,
}

impl MethodType {
    pub fn model(name: &str) -> Self {
        MethodType::Model(name.to_string())
    }
    pub fn gql(sdl: &str) -> Self {
        MethodType::Gql(GqlType {
            sdl: sdl.to_string(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodArg {
    #[serde(rename = "type")]
    pub type_: MethodType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// gqlize `DefinitionDeprecations`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Deprecations {
    #[serde(default)]
    pub fields: IndexMap<String, String>,
    #[serde(default)]
    pub class_methods: IndexMap<String, String>,
    #[serde(default)]
    pub instance_methods: IndexMap<String, String>,
}

impl Definition {
    /// utilize `deprecationFor(definition, "fields", key, declared)`: the map
    /// wins; an empty reason is no deprecation.
    pub fn field_deprecation(&self, key: &str) -> Option<String> {
        let declared = self.define.get(key).and_then(|f| f.deprecated.clone());
        self.deprecations
            .fields
            .get(key)
            .filter(|r| !r.is_empty())
            .cloned()
            .or(declared)
            .filter(|r| !r.is_empty())
    }

    /// `deprecationFor(definition, "classMethods", key, declared)`.
    pub fn class_method_deprecation(&self, key: &str, declared: Option<&String>) -> Option<String> {
        self.deprecations
            .class_methods
            .get(key)
            .filter(|r| !r.is_empty())
            .or(declared)
            .cloned()
            .filter(|r| !r.is_empty())
    }

    /// `deprecationFor(definition, "fields", key, declared)` for a method.
    pub fn method_field_deprecation(&self, key: &str, declared: Option<&String>) -> Option<String> {
        self.deprecations
            .fields
            .get(key)
            .filter(|r| !r.is_empty())
            .or(declared)
            .cloned()
            .filter(|r| !r.is_empty())
    }

    /// utilize `modelDeprecation`.
    pub fn model_deprecation(&self) -> Option<String> {
        self.deprecated.clone().filter(|r| !r.is_empty())
    }
}

/// A column (gqlize's `DefinitionField`, Sequelize's attribute options).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldDefinition {
    #[serde(rename = "type")]
    pub data_type: DataType,
    /// The column the attribute is stored in (Sequelize's `field`); the
    /// attribute's own name when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default)]
    pub allow_null: Option<bool>,
    #[serde(default)]
    pub default_value: Option<Value>,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub auto_increment: bool,
    #[serde(default)]
    pub unique: Option<Value>,
    /// The field's description (`comment` is Sequelize's spelling; this wins).
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    /// Lets a client write a primary or foreign key (off by default).
    #[serde(default)]
    pub writable: Option<bool>,
    /// A deprecation reason for the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated: Option<String>,
}

/// Sequelize model options.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOptions {
    /// Adds `createdAt` / `updatedAt` (Sequelize's default: on).
    #[serde(default = "yes")]
    pub timestamps: bool,
    /// Soft delete: adds `deletedAt`.
    #[serde(default)]
    pub paranoid: bool,
    #[serde(default)]
    pub table_name: Option<String>,
    #[serde(default)]
    pub freeze_table_name: bool,
    /// The database schema the table lives in (Sequelize's `schema`): every
    /// statement ormize builds for the model names it as `schema.table`.
    /// Unset, the table is unqualified (the connection's search path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// More soft-delete columns on a paranoid model, set with `deletedAt` by
    /// every delete and cleared with it by every restore: field → what a
    /// delete writes there. `"$now"` is the delete's time, `"$uuid"` a new
    /// UUID per delete call (shared by the rows it deletes), `"$context.a.b"`
    /// the request context's value at that path; anything else is written
    /// as it is. The fields must be declared.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub soft_delete: IndexMap<String, Value>,
    /// Optimistic locking (Sequelize's `version`): `true` adds a `version`
    /// field, a string names the field (declared, or added). Every update,
    /// delete and restore checks the row is still at the version it was read
    /// at and raises it; a row that moved on is refused as stale
    /// ([`crate::STALE`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<VersionOption>,
    /// Postgres row-level security (gqlize `options.rls`); see [`crate::rls`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rls: Option<crate::rls::RlsOptions>,
    /// Global filters (gqlize `options.filters`): static `where`s every read,
    /// update and delete of the model passes through, by name.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub filters: IndexMap<String, GlobalFilter>,
    /// Flattened 1:1 extension side tables, by name ([`crate::side`]): each
    /// side's fields are the model's as `<name>.<field>`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub sides: IndexMap<String, SideDefinition>,
}

/// One side table (`options.sides.<name>`, [`crate::side::SideTable`]).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SideDefinition {
    /// The schema the side table lives in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub table: String,
    /// The side's key column (default: the owner's primary key column).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Its fields, by their own names (`category` for `reports.category`).
    #[serde(default)]
    pub define: IndexMap<String, FieldDefinition>,
    /// The side shares the owner's soft-delete columns.
    #[serde(default)]
    pub soft_delete: bool,
    /// A version column raised with the owner's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The side table's own row-level security.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rls: Option<crate::rls::RlsOptions>,
}

/// `options.version`: `true` / `false`, or the version field's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VersionOption {
    On(bool),
    Field(String),
}

impl VersionOption {
    /// The version field, when locking is on.
    pub fn field(&self) -> Option<&str> {
        match self {
            VersionOption::On(true) => Some("version"),
            VersionOption::On(false) => None,
            VersionOption::Field(f) => Some(f),
        }
    }
}

/// One global filter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalFilter {
    #[serde(rename = "where")]
    pub where_: Value,
    /// `read` / `update` / `delete` (default: all three).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operations: Option<Vec<String>>,
}

impl Definition {
    /// ormize `validateFilters`.
    pub fn validate_filters(&self) -> Result<(), String> {
        for (name, f) in &self.options.filters {
            if !f.where_.as_object().is_some_and(|o| !o.is_empty()) {
                return Err(format!(
                    "Global filter '{name}' on '{}' has an empty or missing 'where'.",
                    self.name
                ));
            }
            for op in f.operations.iter().flatten() {
                if !matches!(op.as_str(), "read" | "update" | "delete") {
                    return Err(format!(
                        "Global filter '{name}' on '{}' lists operation '{op}'. Only 'read', 'update' and 'delete' are valid; 'create' has no rows to filter.",
                        self.name
                    ));
                }
            }
        }
        Ok(())
    }
}

impl Default for ModelOptions {
    fn default() -> Self {
        ModelOptions {
            timestamps: true,
            paranoid: false,
            table_name: None,
            freeze_table_name: false,
            schema: None,
            soft_delete: IndexMap::new(),
            version: None,
            rls: None,
            filters: IndexMap::new(),
            sides: IndexMap::new(),
        }
    }
}

fn yes() -> bool {
    true
}

/// A relationship (gqlize's `Relationship`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Relationship {
    #[serde(rename = "type")]
    pub kind: RelationshipKind,
    /// The target model's name.
    pub model: String,
    /// The relationship's name: its field name.
    pub name: String,
    #[serde(default)]
    pub options: RelationshipOptions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RelationshipKind {
    BelongsTo,
    HasOne,
    HasMany,
    BelongsToMany,
}

impl RelationshipKind {
    /// The spelling gqlize uses in type names (`hasMany`).
    pub fn as_str(self) -> &'static str {
        match self {
            RelationshipKind::BelongsTo => "belongsTo",
            RelationshipKind::HasOne => "hasOne",
            RelationshipKind::HasMany => "hasMany",
            RelationshipKind::BelongsToMany => "belongsToMany",
        }
    }

    pub fn is_collection(self) -> bool {
        matches!(
            self,
            RelationshipKind::HasMany | RelationshipKind::BelongsToMany
        )
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RelationshipOptions {
    #[serde(default)]
    pub foreign_key: Option<String>,
    #[serde(default)]
    pub source_key: Option<String>,
    #[serde(default)]
    pub target_key: Option<String>,
    #[serde(default)]
    pub through: Option<String>,
    #[serde(default)]
    pub other_key: Option<String>,
}

/// Descriptions kept apart from the declarations they describe.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comments {
    /// Field and relationship descriptions, by name. Wins over a field's own.
    #[serde(default)]
    pub fields: IndexMap<String, String>,
    #[serde(default)]
    pub class_methods: IndexMap<String, String>,
    #[serde(default)]
    pub instance_methods: IndexMap<String, String>,
}

/// A Sequelize data type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawType", into = "RawType")]
pub struct DataType {
    pub name: String,
    pub args: Vec<Value>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum RawType {
    Name(String),
    WithArgs(Vec<Value>),
}

impl From<RawType> for DataType {
    fn from(r: RawType) -> Self {
        match r {
            RawType::Name(name) => DataType { name, args: vec![] },
            RawType::WithArgs(mut v) => {
                let name = match v.first() {
                    Some(Value::String(s)) => s.clone(),
                    _ => String::new(),
                };
                if !v.is_empty() {
                    v.remove(0);
                }
                DataType { name, args: v }
            }
        }
    }
}

impl From<DataType> for RawType {
    fn from(t: DataType) -> Self {
        if t.args.is_empty() {
            RawType::Name(t.name)
        } else {
            let mut v = vec![Value::String(t.name)];
            v.extend(t.args);
            RawType::WithArgs(v)
        }
    }
}

impl DataType {
    pub fn new(name: &str) -> Self {
        DataType {
            name: name.into(),
            args: vec![],
        }
    }
}
