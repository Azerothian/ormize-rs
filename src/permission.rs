//! Permissions, as gqlize's `options.permission` bag (utilize `gate.ts`,
//! `permissions.ts`).
//!
//! Two kinds of key:
//! - **build-time gates** decide which schema elements exist (`model`,
//!   `field`, `mutationCreate`, ...). Every gate defaults to *allow*, the way
//!   an absent predicate does in gqlize;
//! - **`scope`** (resolution time) decides which *rows* an operation may read
//!   or write, per request, from the request context.
//!
//! [`RoleBased`] compiles gqlize's role rules tree (`createRoleBasedPermissions`)
//! into a [`Permission`]. Hand-written permissions implement the trait.

use serde_json::{Map, Value};

/// A request context, as JSON (gqlize's GraphQL context: `{user: {...}}`).
pub type Context = Value;

/// The operations a scope is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeOperation {
    Read,
    Create,
    Update,
    Delete,
}

impl ScopeOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            ScopeOperation::Read => "read",
            ScopeOperation::Create => "create",
            ScopeOperation::Update => "update",
            ScopeOperation::Delete => "delete",
        }
    }
}

/// What `scope` answers: no opinion (unscoped), a deny, or a filter (a
/// portable `where`) plus, for creates, values to force onto the row.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Scope {
    #[default]
    Unscoped,
    Deny,
    Filter {
        where_: Option<Value>,
        set: Option<Map<String, Value>>,
    },
}

/// gqlize's permission bag. Every method defaults to allow / unscoped.
#[allow(unused_variables)]
pub trait Permission: Send + Sync {
    fn model(&self, model: &str) -> bool {
        true
    }
    fn query(&self, model: &str) -> bool {
        true
    }
    fn mutation(&self, model: &str) -> bool {
        true
    }
    fn mutation_create(&self, model: &str) -> bool {
        true
    }
    fn mutation_update(&self, model: &str) -> bool {
        true
    }
    fn mutation_delete(&self, model: &str) -> bool {
        true
    }
    fn mutation_restore(&self, model: &str) -> bool {
        true
    }
    fn query_deleted(&self, model: &str) -> bool {
        true
    }
    fn mutation_csv(&self, model: &str) -> bool {
        true
    }
    fn query_csv(&self, model: &str) -> bool {
        true
    }
    fn query_extension(&self, name: &str) -> bool {
        true
    }
    fn mutation_extension(&self, name: &str) -> bool {
        true
    }
    fn field(&self, model: &str, field: &str) -> bool {
        true
    }
    fn relationship(&self, model: &str, relationship: &str, target: &str) -> bool {
        true
    }
    fn query_class_methods(&self, model: &str, method: &str) -> bool {
        true
    }
    fn mutation_class_methods(&self, model: &str, method: &str) -> bool {
        true
    }
    fn query_instance_methods(&self, model: &str, method: &str) -> bool {
        true
    }
    fn mutation_instance_methods(&self, model: &str, method: &str) -> bool {
        true
    }
    fn mutation_create_input(&self, model: &str, field: &str) -> bool {
        true
    }
    fn mutation_update_input(&self, model: &str, field: &str) -> bool {
        true
    }
    /// Resolution time: which rows `operation` may touch on `model`.
    fn scope(&self, model: &str, operation: ScopeOperation, context: &Context) -> Scope {
        Scope::Unscoped
    }
    /// Whether any `scope` is configured (lets readers skip the work).
    fn has_scope(&self) -> bool {
        false
    }
    /// Refuse, rather than run, a write whose client filter (root or
    /// nested) names a field or relationship [`Self::field`] /
    /// [`Self::relationship`] denies ([`check_where`]). Off by default: a
    /// projection that builds its schema from the gates never lets a client
    /// name one. A [`crate::read::Reader`] checks whenever it is given a
    /// permission ([`crate::read::Reader::permission`]).
    fn refuse_denied_fields(&self) -> bool {
        false
    }
    /// Whether the request includes side table `side` of `model`
    /// ([`crate::side`]): an excluded side is not read or written, its
    /// fields are absent from rows, and naming one of them is refused
    /// ([`crate::SIDE_NOT_INCLUDED`]). Reads ask the reader's permission
    /// ([`crate::read::Reader::permission`]), writes the scope's
    /// ([`crate::scope::ScopeCx::permission`]). Default: included.
    fn side(&self, model: &str, side: &str) -> bool {
        true
    }
}

/// The mutation kinds of `isMutationAllowed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationKind {
    Create,
    Update,
    Delete,
    Restore,
}

/// The gate helpers of utilize `gate.ts`, over an optional bag.
#[derive(Clone, Copy, Default)]
pub struct Gates<'a>(pub Option<&'a dyn Permission>);

impl<'a> Gates<'a> {
    pub fn model(&self, model: &str) -> bool {
        self.0.is_none_or(|p| p.model(model))
    }
    pub fn query(&self, model: &str) -> bool {
        self.0.is_none_or(|p| p.query(model))
    }
    pub fn mutation(&self, model: &str) -> bool {
        self.0.is_none_or(|p| p.mutation(model))
    }
    /// `isFieldAllowed`: `id` is always allowed.
    ///
    /// This is gqlize's rule (utilize `gate.ts`), kept on purpose: `id` is a
    /// model's Relay identity, which every object type keeps whatever the
    /// bag says, and the conformance goldens depend on it. It goes by name:
    /// it exempts a field called `id` (Sequelize's default key). A primary key
    /// of another name is exempt from ormize's own refusals too
    /// ([`Self::field_of`], used by [`check_where`] / [`check_order`]).
    pub fn field(&self, model: &str, field: &str) -> bool {
        field == "id" || self.0.is_none_or(|p| p.field(model, field))
    }
    /// [`Self::field`] for a resolved model: `id`, and also the model's
    /// primary key fields whatever their name (a key is the row's identity,
    /// as `id` is). ormize's own checks ([`check_where`], [`check_order`])
    /// use this; [`Self::field`] stays gqlize's by-name rule for projections.
    pub fn field_of(&self, model: &crate::model::Model, field: &str) -> bool {
        model.primary_keys.iter().any(|k| k == field) || self.field(&model.name, field)
    }
    /// `isFieldExposed`: not ignored, and allowed.
    pub fn field_exposed(&self, ignore_fields: &[String], model: &str, field: &str) -> bool {
        !ignore_fields.iter().any(|f| f == field) && self.field(model, field)
    }
    pub fn relationship(&self, model: &str, rel: &str, target: &str) -> bool {
        self.0.is_none_or(|p| p.relationship(model, rel, target))
    }
    pub fn query_deleted(&self, model: &str) -> bool {
        self.0.is_none_or(|p| p.query_deleted(model))
    }
    pub fn mutation_kind(&self, model: &str, kind: MutationKind) -> bool {
        self.0.is_none_or(|p| match kind {
            MutationKind::Create => p.mutation_create(model),
            MutationKind::Update => p.mutation_update(model),
            MutationKind::Delete => p.mutation_delete(model),
            MutationKind::Restore => p.mutation_restore(model),
        })
    }
    /// `isInputFieldAllowed`.
    pub fn input_field(&self, model: &str, field: &str, update: bool) -> bool {
        self.0.is_none_or(|p| {
            if update {
                p.mutation_update_input(model, field)
            } else {
                p.mutation_create_input(model, field)
            }
        })
    }
    pub fn query_instance_method(&self, model: &str, method: &str) -> bool {
        self.0
            .is_none_or(|p| p.query_instance_methods(model, method))
    }
    pub fn mutation_instance_method(&self, model: &str, method: &str) -> bool {
        self.0
            .is_none_or(|p| p.mutation_instance_methods(model, method))
    }
    pub fn query_class_method(&self, model: &str, method: &str) -> bool {
        self.0.is_none_or(|p| p.query_class_methods(model, method))
    }
    pub fn mutation_class_method(&self, model: &str, method: &str) -> bool {
        self.0
            .is_none_or(|p| p.mutation_class_methods(model, method))
    }
    pub fn query_extension(&self, name: &str) -> bool {
        self.0.is_none_or(|p| p.query_extension(name))
    }
    pub fn mutation_extension(&self, name: &str) -> bool {
        self.0.is_none_or(|p| p.mutation_extension(name))
    }
    pub fn query_csv(&self, model: &str) -> bool {
        self.0.is_none_or(|p| p.query_csv(model))
    }
    pub fn mutation_csv(&self, model: &str) -> bool {
        self.0.is_none_or(|p| p.mutation_csv(model))
    }
    /// [`Permission::side`]: no bag includes every side.
    pub fn side(&self, model: &str, side: &str) -> bool {
        self.0.is_none_or(|p| p.side(model, side))
    }
}

// ----- refusing denied fields in filters and sorts ---------------------------

/// [`crate::OrmError::code`] of a filter, sort or keyset cursor that names a
/// field (or relationship) the permission denies: refused (a 403), never
/// silently dropped. Extensions: `model`, `field`, `use` (`filter` /
/// `sort`).
pub const FORBIDDEN_FIELD: &str = "FORBIDDEN_FIELD";

/// The [`FORBIDDEN_FIELD`] error.
pub fn forbidden_field(model: &str, field: &str, use_: &str) -> crate::OrmError {
    let mut ext = Map::new();
    ext.insert("code".into(), Value::from(FORBIDDEN_FIELD));
    ext.insert("model".into(), Value::from(model));
    ext.insert("field".into(), Value::from(field));
    ext.insert("use".into(), Value::from(use_));
    crate::OrmError::with_extensions(
        format!("Not permitted: `{model}.{field}` cannot be used in a {use_}."),
        ext,
    )
}

/// Refuse a portable `where` on `model` that names a field
/// ([`Gates::field`]) or relationship ([`Gates::relationship`]) the gates
/// deny, through `and` / `or` / `not` and into relationship quantifiers
/// (checked against their target). An exposed method's `where: "column"` is
/// checked as its column. Custom `where` operators (model code) and scope
/// markers (`__via`) are not client fields and are let through; so are keys
/// the filter compiler will reject anyway.
pub fn check_where(
    registry: &crate::Registry,
    gates: Gates<'_>,
    model: &str,
    where_: &Value,
) -> Result<(), crate::OrmError> {
    let Some(m) = registry.model(model) else {
        return Ok(());
    };
    let Value::Object(o) = where_ else {
        return Ok(());
    };
    for (key, v) in o {
        match key.as_str() {
            "and" | "or" => {
                let items = match v {
                    Value::Array(a) => a.iter().collect(),
                    other => vec![other],
                };
                for item in items {
                    check_where(registry, gates, model, item)?;
                }
                continue;
            }
            "not" if m.field("not").is_none() => {
                check_where(registry, gates, model, v)?;
                continue;
            }
            "__via" => continue,
            _ => {}
        }
        if m.field(key).is_some() {
            if !gates.field_of(m, key) {
                return Err(forbidden_field(model, key, "filter"));
            }
            continue;
        }
        if let Some(a) = m.associations.get(key) {
            if !gates.relationship(model, key, &a.target) {
                return Err(forbidden_field(model, key, "filter"));
            }
            if let Some((_, inner)) = crate::filter::parse_quantifier(v) {
                check_where(registry, gates, &a.target, &Value::Object(inner.clone()))?;
            }
            continue;
        }
        let declared = m
            .definition
            .expose
            .instance_methods
            .query
            .get(key)
            .and_then(|d| d.where_.as_ref());
        if let Some(Value::String(column)) = declared {
            if m.field(column).is_some() && !gates.field_of(m, column) {
                return Err(forbidden_field(model, column, "filter"));
            }
        } else if let Some(op) = m.methods.where_operators.get(key) {
            // a `where` operator stands for the filter it expands to
            check_where(registry, gates, model, &op(v)?)?;
        }
    }
    Ok(())
}

/// Refuse an order on `model` that sorts by a field the gates deny (an
/// exposed method's `orderBy` is checked as the fields it stands for). The
/// primary key tiebreaker ormize appends is not the client's and is not
/// checked.
pub fn check_order(
    registry: &crate::Registry,
    gates: Gates<'_>,
    model: &str,
    order: &[(String, bool)],
) -> Result<(), crate::OrmError> {
    let Some(m) = registry.model(model) else {
        return Ok(());
    };
    for (field, _) in crate::read::expand_order(m, order) {
        if m.field(&field).is_some() && !gates.field_of(m, &field) {
            return Err(forbidden_field(model, &field, "sort"));
        }
    }
    Ok(())
}

// ----- the role-based compiler (utilize permissions.ts) ----------------------

const ONE_ARG_GATES: &[(&str, &[&str])] = &[
    ("model", &["model"]),
    ("query", &["query"]),
    ("mutation", &["mutation"]),
    ("mutationCreate", &["mutationCreate"]),
    ("mutationUpdate", &["mutationUpdate"]),
    ("mutationDelete", &["mutationDelete"]),
    ("queryDeleted", &["queryDeleted"]),
    ("mutationRestore", &["mutationRestore"]),
    ("mutationCsv", &["mutationCsv"]),
    ("queryCsv", &["queryCsv"]),
    ("queryExtension", &["queryExtension", "extensions"]),
    ("mutationExtension", &["mutationExtension", "extensions"]),
];

const TWO_ARG_GATES: &[(&str, &[&str])] = &[
    ("field", &["field"]),
    ("relationship", &["relationship"]),
    ("queryClassMethods", &["queryClassMethods"]),
    ("mutationClassMethods", &["mutationClassMethods"]),
    ("queryInstanceMethods", &["queryInstanceMethods"]),
    ("mutationInstanceMethods", &["mutationInstanceMethods"]),
    ("mutationCreateInput", &["mutationCreateInput", "field"]),
    ("mutationUpdateInput", &["mutationUpdateInput", "field"]),
];

/// How a compiled scope finds the principal in a request context.
pub type PrincipalReader = fn(&Context) -> Option<Map<String, Value>>;

/// `context.user || context.principal || context.req.user || context.request.user`.
pub fn default_principal(context: &Context) -> Option<Map<String, Value>> {
    let truthy = |v: Option<&Value>| -> Option<Map<String, Value>> {
        match v {
            Some(Value::Object(o)) => Some(o.clone()),
            _ => None,
        }
    };
    let o = context.as_object()?;
    truthy(o.get("user"))
        .or_else(|| truthy(o.get("principal")))
        .or_else(|| truthy(o.get("req").and_then(|r| r.get("user"))))
        .or_else(|| truthy(o.get("request").and_then(|r| r.get("user"))))
}

/// `createRoleBasedPermissions` options.
#[derive(Clone)]
pub struct RoleBasedOptions {
    /// Deny any surface no rule mentions. Defaults to `true`.
    pub default_deny: bool,
    /// Rules merged *under* the role's own rules.
    pub defaults: Value,
    pub principal: PrincipalReader,
}

impl Default for RoleBasedOptions {
    fn default() -> Self {
        RoleBasedOptions {
            default_deny: true,
            defaults: Value::Object(Map::new()),
            principal: default_principal,
        }
    }
}

impl RoleBasedOptions {
    /// From gqlize's JSON options (`{defaultDeny, defaults}`).
    pub fn from_json(v: &Value) -> Self {
        let mut o = RoleBasedOptions::default();
        if let Some(Value::Bool(b)) = v.get("defaultDeny") {
            o.default_deny = *b;
        }
        if let Some(d) = v.get("defaults") {
            o.defaults = d.clone();
        }
        o
    }
}

/// The npm `deepmerge` package's merge: objects merge recursively, arrays
/// concatenate, anything else is replaced by `source`.
pub fn deepmerge(target: &Value, source: &Value) -> Value {
    match (target, source) {
        (Value::Object(t), Value::Object(s)) => {
            let mut out = t.clone();
            for (k, v) in s {
                let merged = match t.get(k) {
                    Some(tv) => deepmerge(tv, v),
                    None => v.clone(),
                };
                out.insert(k.clone(), merged);
            }
            Value::Object(out)
        }
        (Value::Array(t), Value::Array(s)) => Value::Array(t.iter().chain(s).cloned().collect()),
        _ => source.clone(),
    }
}

fn decide_key(v: Option<&Value>) -> Option<bool> {
    match v.and_then(Value::as_str) {
        Some("deny") => Some(false),
        Some("allow") => Some(true),
        _ => None,
    }
}

fn decide_one(node: Option<&Value>, name: &str) -> Option<bool> {
    if let Some(b) = decide_key(node) {
        return Some(b);
    }
    decide_key(node?.as_object()?.get(name))
}

fn decide_two(node: Option<&Value>, model: &str, name: &str) -> Option<bool> {
    if let Some(b) = decide_key(node) {
        return Some(b);
    }
    let model_node = node?.as_object()?.get(model);
    if let Some(b) = decide_key(model_node) {
        return Some(b);
    }
    decide_key(model_node?.as_object()?.get(name))
}

/// One role's compiled permissions (`createRoleBasedPermissions(role, rules, options)`).
#[derive(Clone)]
pub struct RoleBased {
    rules: Map<String, Value>,
    default_deny: bool,
    principal: PrincipalReader,
}

impl RoleBased {
    pub fn new(role: &str, rules: &Value, options: RoleBasedOptions) -> Self {
        let compiled = match rules.get(role) {
            Some(r @ Value::Object(_)) => deepmerge(&options.defaults, r),
            _ => Value::Object(Map::new()),
        };
        let rules = compiled.as_object().cloned().unwrap_or_default();
        let known: Vec<&str> = ONE_ARG_GATES
            .iter()
            .chain(TWO_ARG_GATES)
            .flat_map(|(_, keys)| keys.iter().copied())
            .chain(["scope", "sides"])
            .collect();
        let unknown: Vec<&String> = rules
            .keys()
            .filter(|k| !known.contains(&k.as_str()))
            .collect();
        if !unknown.is_empty() {
            tracing::warn!(
                ?unknown,
                "createRoleBasedPermissions: rules contain keys nothing reads"
            );
        }
        RoleBased {
            rules,
            default_deny: options.default_deny,
            principal: options.principal,
        }
    }

    fn gate(&self, chain: &[&str], decide: impl Fn(Option<&Value>) -> Option<bool>) -> bool {
        let present: Vec<&&str> = chain
            .iter()
            .filter(|k| self.rules.contains_key(**k))
            .collect();
        if present.is_empty() {
            return !self.default_deny;
        }
        for k in present {
            if let Some(d) = decide(self.rules.get(*k)) {
                return d;
            }
        }
        !self.default_deny
    }

    fn one(&self, gate: &str, name: &str) -> bool {
        let chain = ONE_ARG_GATES
            .iter()
            .find(|(g, _)| *g == gate)
            .map(|(_, c)| *c)
            .unwrap_or(&[]);
        self.gate(chain, |n| decide_one(n, name))
    }

    fn two(&self, gate: &str, model: &str, name: &str) -> bool {
        let chain = TWO_ARG_GATES
            .iter()
            .find(|(g, _)| *g == gate)
            .map(|(_, c)| *c)
            .unwrap_or(&[]);
        self.gate(chain, |n| decide_two(n, model, name))
    }
}

impl Permission for RoleBased {
    fn model(&self, model: &str) -> bool {
        self.one("model", model)
    }
    fn query(&self, model: &str) -> bool {
        self.one("query", model)
    }
    fn mutation(&self, model: &str) -> bool {
        self.one("mutation", model)
    }
    fn mutation_create(&self, model: &str) -> bool {
        self.one("mutationCreate", model)
    }
    fn mutation_update(&self, model: &str) -> bool {
        self.one("mutationUpdate", model)
    }
    fn mutation_delete(&self, model: &str) -> bool {
        self.one("mutationDelete", model)
    }
    fn mutation_restore(&self, model: &str) -> bool {
        self.one("mutationRestore", model)
    }
    fn query_deleted(&self, model: &str) -> bool {
        self.one("queryDeleted", model)
    }
    fn mutation_csv(&self, model: &str) -> bool {
        self.one("mutationCsv", model)
    }
    fn query_csv(&self, model: &str) -> bool {
        self.one("queryCsv", model)
    }
    fn query_extension(&self, name: &str) -> bool {
        self.one("queryExtension", name)
    }
    fn mutation_extension(&self, name: &str) -> bool {
        self.one("mutationExtension", name)
    }
    fn field(&self, model: &str, field: &str) -> bool {
        self.two("field", model, field)
    }
    fn relationship(&self, model: &str, relationship: &str, _target: &str) -> bool {
        self.two("relationship", model, relationship)
    }
    /// `rules.sides`: `"allow"` / `"deny"`, per model, or per model and side
    /// (`{Invoice: {reports: "deny"}}`), as the two-name gates. Unlike them,
    /// a role whose rules have no `sides` key includes every side (the side
    /// tables a role sees are opt-out, so `default_deny` does not drop them).
    fn side(&self, model: &str, side: &str) -> bool {
        if !self.rules.contains_key("sides") {
            return true;
        }
        self.gate(&["sides"], |n| decide_two(n, model, side))
    }
    fn query_class_methods(&self, model: &str, method: &str) -> bool {
        self.two("queryClassMethods", model, method)
    }
    fn mutation_class_methods(&self, model: &str, method: &str) -> bool {
        self.two("mutationClassMethods", model, method)
    }
    fn query_instance_methods(&self, model: &str, method: &str) -> bool {
        self.two("queryInstanceMethods", model, method)
    }
    fn mutation_instance_methods(&self, model: &str, method: &str) -> bool {
        self.two("mutationInstanceMethods", model, method)
    }
    fn mutation_create_input(&self, model: &str, field: &str) -> bool {
        self.two("mutationCreateInput", model, field)
    }
    fn mutation_update_input(&self, model: &str, field: &str) -> bool {
        self.two("mutationUpdateInput", model, field)
    }
    fn has_scope(&self) -> bool {
        self.rules.contains_key("scope")
    }
    fn scope(&self, model: &str, operation: ScopeOperation, context: &Context) -> Scope {
        let Some(rules) = self.rules.get("scope") else {
            return Scope::Unscoped;
        };
        match rules.as_str() {
            Some("none" | "allow") => return Scope::Unscoped,
            Some("deny") => return Scope::Deny,
            _ => {}
        }
        let Some(node) = rules.get(model) else {
            return Scope::Unscoped;
        };
        let Some(leaf) = leaf_for_operation(node, operation) else {
            return Scope::Unscoped;
        };
        let principal = (self.principal)(context);
        if principal.is_none() && !matches!(leaf.as_str(), Some("none" | "allow")) {
            return Scope::Deny;
        }
        compile_leaf(leaf, principal.as_ref(), operation).into()
    }
}

const SCOPE_OPERATION_KEYS: &[&str] = &["read", "write", "create", "update", "delete"];

/// `leafForOperation`: an operation map picks the most specific key.
pub fn leaf_for_operation(node: &Value, op: ScopeOperation) -> Option<&Value> {
    let Value::Object(map) = node else {
        return Some(node);
    };
    if !map
        .keys()
        .any(|k| SCOPE_OPERATION_KEYS.contains(&k.as_str()))
    {
        return Some(node);
    }
    if let Some(v) = map.get(op.as_str()) {
        return Some(v);
    }
    if op != ScopeOperation::Read {
        if let Some(v) = map.get("write") {
            return Some(v);
        }
    }
    None
}

/// A compiled leaf: deny, no opinion, or a filter / forced values.
#[derive(Debug, Clone, PartialEq)]
enum Leaf {
    Deny,
    Unscoped,
    Filter {
        where_: Option<Value>,
        set: Option<Map<String, Value>>,
    },
}

impl From<Leaf> for Scope {
    fn from(l: Leaf) -> Self {
        match l {
            Leaf::Deny => Scope::Deny,
            Leaf::Unscoped => Scope::Unscoped,
            Leaf::Filter { where_, set } => Scope::Filter { where_, set },
        }
    }
}

fn ref_of(r: &Value, default_from: &str) -> (String, String) {
    match r {
        Value::String(s) => (s.clone(), default_from.to_string()),
        Value::Object(o) => (
            o.get("field")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            o.get("from")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_from)
                .to_string(),
        ),
        _ => (String::new(), default_from.to_string()),
    }
}

fn compare_leaf(
    field: String,
    from: &str,
    principal: Option<&Map<String, Value>>,
    op: ScopeOperation,
) -> Leaf {
    let value = principal.and_then(|p| p.get(from)).filter(|v| !v.is_null());
    let Some(value) = value else {
        return Leaf::Deny;
    };
    let where_ = Some(serde_json::json!({ field.clone(): { "eq": value } }));
    if op == ScopeOperation::Create {
        // a create has no rows to narrow: the value is forced onto the row,
        // and the `where` is what the created row is re-checked against
        // (so a `before` hook or transform cannot move it out of scope)
        let mut set = Map::new();
        set.insert(field, value.clone());
        return Leaf::Filter {
            where_,
            set: Some(set),
        };
    }
    Leaf::Filter { where_, set: None }
}

fn compile_leaf(leaf: &Value, principal: Option<&Map<String, Value>>, op: ScopeOperation) -> Leaf {
    match leaf {
        Value::String(s) if s == "deny" => return Leaf::Deny,
        Value::String(s) if s == "none" || s == "allow" => return Leaf::Unscoped,
        Value::Object(_) => {}
        _ => return Leaf::Unscoped,
    }
    let o = leaf.as_object().expect("object");
    if let Some(r) = o.get("own") {
        let (field, from) = ref_of(r, "id");
        return compare_leaf(field, &from, principal, op);
    }
    if let Some(r) = o.get("tenant") {
        let (field, from) = ref_of(r, "tenantId");
        return compare_leaf(field, &from, principal, op);
    }
    if let Some(r) = o.get("group") {
        let (field, from) = ref_of(r, "groupIds");
        return match principal.and_then(|p| p.get(&from)) {
            Some(Value::Array(members)) if !members.is_empty() => Leaf::Filter {
                where_: Some(serde_json::json!({ field: { "in": members } })),
                set: None,
            },
            _ => Leaf::Deny,
        };
    }
    if let Some(Value::Array(entries)) = o.get("any") {
        let live: Vec<Leaf> = entries
            .iter()
            .map(|e| compile_leaf(e, principal, op))
            .filter(|b| *b != Leaf::Deny)
            .collect();
        if live.is_empty() {
            return Leaf::Deny;
        }
        if live.contains(&Leaf::Unscoped) {
            return Leaf::Unscoped;
        }
        // Every branch's `where` (on a create an `own` / `tenant` branch
        // carries its forced value as one too) is ORed. A create forces the
        // values of the first branch that forces any, so it never runs
        // unscoped, and the created row is re-checked against the OR. TS
        // ormize drops the `set`s here, leaving an `any` of `own` / `tenant`
        // branches unscoped on create.
        let mut wheres: Vec<Value> = Vec::new();
        let mut forced: Option<Map<String, Value>> = None;
        for branch in live {
            let Leaf::Filter { where_, set } = branch else {
                continue;
            };
            let w = match (where_, &set) {
                (Some(w), _) => w,
                // forced values alone: the row must carry them
                (None, Some(s)) if !s.is_empty() => Value::Object(
                    s.iter()
                        .map(|(k, v)| (k.clone(), serde_json::json!({ "eq": v })))
                        .collect(),
                ),
                (None, _) => return Leaf::Unscoped,
            };
            wheres.push(w);
            if forced.is_none() {
                forced = set;
            }
        }
        return match wheres.len() {
            0 => Leaf::Unscoped,
            1 => Leaf::Filter {
                where_: wheres.into_iter().next(),
                set: forced,
            },
            _ => Leaf::Filter {
                where_: Some(serde_json::json!({ "or": wheres })),
                set: forced,
            },
        };
    }
    if let Some(Value::Array(entries)) = o.get("all") {
        let branches: Vec<Leaf> = entries
            .iter()
            .map(|e| compile_leaf(e, principal, op))
            .collect();
        if branches.contains(&Leaf::Deny) {
            return Leaf::Deny;
        }
        let mut wheres = Vec::new();
        let mut set = Map::new();
        for b in branches {
            if let Leaf::Filter { where_, set: s } = b {
                wheres.extend(where_);
                if let Some(s) = s {
                    set.extend(s);
                }
            }
        }
        let where_ = match wheres.len() {
            0 => None,
            1 => wheres.into_iter().next(),
            _ => Some(serde_json::json!({ "and": wheres })),
        };
        let set = if set.is_empty() { None } else { Some(set) };
        return if where_.is_none() && set.is_none() {
            Leaf::Unscoped
        } else {
            Leaf::Filter { where_, set }
        };
    }
    if let Some(inner) = o.get("not") {
        let inner_op = if op == ScopeOperation::Create {
            ScopeOperation::Read
        } else {
            op
        };
        return match compile_leaf(inner, principal, inner_op) {
            Leaf::Deny => Leaf::Deny,
            Leaf::Unscoped => Leaf::Unscoped,
            Leaf::Filter { where_: None, .. } => Leaf::Unscoped,
            Leaf::Filter {
                where_: Some(w), ..
            } => Leaf::Filter {
                where_: Some(serde_json::json!({ "not": w })),
                set: None,
            },
        };
    }
    if let Some(Value::String(via)) = o.get("via") {
        let path: Vec<&str> = via.split('.').collect();
        if path.iter().any(|p| p.is_empty()) {
            return Leaf::Unscoped;
        }
        let mut matched = Map::new();
        if let Some(Value::Object(m)) = o.get("match") {
            for (field, value) in m {
                if let Some(key) = value.as_str().and_then(|s| s.strip_prefix("$principal.")) {
                    match principal.and_then(|p| p.get(key)).filter(|v| !v.is_null()) {
                        Some(v) => {
                            matched.insert(field.clone(), serde_json::json!({ "eq": v }));
                        }
                        None => return Leaf::Deny,
                    }
                } else {
                    matched.insert(field.clone(), serde_json::json!({ "eq": value }));
                }
            }
        }
        return Leaf::Filter {
            where_: Some(serde_json::json!({ "__via": { "path": path, "match": matched } })),
            set: None,
        };
    }
    Leaf::Unscoped
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deepmerge_like_npm() {
        assert_eq!(
            deepmerge(
                &json!({"field": {"User": {"password": "deny"}}, "a": [1]}),
                &json!({"field": {"User": "allow"}, "a": [2]})
            ),
            json!({"field": {"User": "allow"}, "a": [1, 2]})
        );
    }

    #[test]
    fn role_based_sides() {
        let rules = json!({
            "none": {"model": "allow"},
            "some": {"sides": {"Invoice": {"reports": "deny"}, "Order": "deny"}},
            "all": {"sides": "deny"}
        });
        let o = RoleBasedOptions::default;
        let none = RoleBased::new("none", &rules, o());
        assert!(none.side("Invoice", "reports"), "no `sides` key: included");
        let some = RoleBased::new("some", &rules, o());
        assert!(!some.side("Invoice", "reports"));
        assert!(!some.side("Order", "crm"));
        assert!(!some.side("Invoice", "crm"), "undecided: defaultDeny");
        let lax = RoleBased::new(
            "some",
            &rules,
            RoleBasedOptions {
                default_deny: false,
                ..o()
            },
        );
        assert!(lax.side("Invoice", "crm"));
        assert!(!RoleBased::new("all", &rules, o()).side("Invoice", "reports"));
    }

    #[test]
    fn role_based_gates() {
        let rules = json!({
            "admin": {"model": "allow", "field": {"User": {"password": "deny"}}},
            "user": {"mutation": "deny", "model": {"User": "allow"}}
        });
        let admin = RoleBased::new("admin", &rules, RoleBasedOptions::default());
        assert!(admin.model("User"));
        assert!(!admin.field("User", "password"));
        assert!(!admin.field("User", "name"), "defaultDeny");
        assert!(
            !admin.mutation_create_input("User", "password"),
            "falls back to field"
        );
        let user = RoleBased::new(
            "user",
            &rules,
            RoleBasedOptions {
                default_deny: false,
                ..Default::default()
            },
        );
        assert!(!user.mutation("User"));
        assert!(user.model("User"));
        assert!(user.model("Other"), "no opinion, defaultDeny off");
        let nobody = RoleBased::new("ghost", &rules, RoleBasedOptions::default());
        assert!(!nobody.model("User"));
    }

    #[test]
    fn scope_sugar() {
        let rules = json!({"user": {"scope": {
            "Task": {"read": {"any": [{"own": "ownerId"}, {"group": "teamId"}]}, "write": {"own": "ownerId"}},
            "Note": "none"
        }}});
        let p = RoleBased::new("user", &rules, RoleBasedOptions::default());
        let ctx = json!({"user": {"id": 7, "groupIds": [1, 2]}});
        assert_eq!(
            p.scope("Task", ScopeOperation::Read, &ctx),
            Scope::Filter {
                where_: Some(json!({"or": [{"ownerId": {"eq": 7}}, {"teamId": {"in": [1, 2]}}]})),
                set: None
            }
        );
        assert_eq!(
            p.scope("Task", ScopeOperation::Create, &ctx),
            Scope::Filter {
                where_: Some(json!({"ownerId": {"eq": 7}})),
                set: Some(json!({"ownerId": 7}).as_object().unwrap().clone())
            }
        );
        assert_eq!(
            p.scope("Task", ScopeOperation::Read, &json!({})),
            Scope::Deny
        );
        assert_eq!(
            p.scope("Other", ScopeOperation::Read, &ctx),
            Scope::Unscoped
        );
    }
}
