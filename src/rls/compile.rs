//! The policy compiler: a portable `where` → the SQL text of a policy
//! expression (gqlize's `ormize-adapter-sequelize/src/rls/compile-policy.ts`,
//! with the `PolicyCompilerHost` / `HopFunctionRegistry` that
//! `buildCompilerHost` builds over Sequelize, here built over a [`Registry`]).
//!
//! - `rls.setting(…)` markers become `(SELECT nullif(current_setting(…), '')::<type>)`;
//! - relationship quantifiers (`some` / `none` / `every`, `is` / `isNot`)
//!   become correlated `EXISTS` subqueries with `_rls<n>` aliases;
//! - a hop that reaches a table with RLS runs in a generated `SECURITY
//!   DEFINER` function instead (a policy reading its own table, or a table
//!   whose policy reads back, is otherwise infinite recursion in Postgres);
//! - `__via` markers (from [`compile_rls_policies`](super::compile_rls_policies))
//!   resolve into `is` / `some` chains against the association graph.
//!
//! Policy hops through a `belongsToMany` are not ported (the model layer
//! has `belongsToMany`; a quantifier over one in a policy fails).

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::definition::{DataType, RelationshipKind};
use crate::model::Registry;

use super::{is_setting, is_sql_fragment, js_number, RlsError};

const LOGICAL: [&str; 3] = ["and", "or", "not"];
const MANY_QUANTIFIERS: [&str; 3] = ["some", "none", "every"];
const SINGLE_QUANTIFIERS: [&str; 2] = ["is", "isNot"];
const THROUGH_SCOPE_KEY: &str = "__throughScope";
const HOP_PREFIX: &str = "gqlize_rls_";

/// A generated hop function (`HopFunction` in `sync-row-security.ts`).
#[derive(Debug, Clone, PartialEq)]
pub struct HopFunction {
    /// Unquoted name, `gqlize_rls_<hash of body and type>`.
    pub name: String,
    /// Schema-qualified, quoted name, as policies call it.
    pub qualified: String,
    pub body: String,
    pub return_type: String,
    /// Formatted `TO` entries of the policies that call it, in first-seen order.
    pub roles: IndexSet<String>,
}

/// One association as the compiler sees it (gqlize's `Association`).
struct Assoc {
    name: String,
    kind: RelationshipKind,
    source: String,
    target: String,
    foreign_key: String,
    source_key: String,
    target_key: String,
}

/// Compiles policy expressions over a registry, collecting hop functions.
///
/// One compiler is one `buildCompilerHost`: hop functions accumulate across
/// every expression it compiles.
pub struct PolicyCompiler<'a> {
    registry: &'a Registry,
    /// Sequelize's `options.schema`: tables are qualified with it when set.
    table_schema: Option<String>,
    /// The schema hop functions live in (`table_schema`, else `public`).
    pub(crate) schema: String,
    pub(crate) hops: IndexMap<String, HopFunction>,
}

struct Ctx {
    n: usize,
    in_function: bool,
}

impl Ctx {
    fn next(&mut self) -> String {
        let a = format!("_rls{}", self.n);
        self.n += 1;
        a
    }
}

impl<'a> PolicyCompiler<'a> {
    /// A compiler for `registry`. `schema` is the database schema the tables
    /// (and hop functions) live in; `None` means unqualified tables and hop
    /// functions in `public`, gqlize's default.
    pub fn new(registry: &'a Registry, schema: Option<&str>) -> Self {
        PolicyCompiler {
            registry,
            table_schema: schema.map(str::to_string),
            schema: schema.unwrap_or("public").to_string(),
            hops: IndexMap::new(),
        }
    }

    /// Every hop function compiled so far, in the order they were first needed.
    pub fn hop_functions(&self) -> impl Iterator<Item = &HopFunction> {
        self.hops.values()
    }

    // ----- the host ---------------------------------------------------------

    /// Sequelize's Postgres `quoteIdentifier`: double quotes stripped, then
    /// wrapped in double quotes.
    pub(crate) fn quote_identifier(id: &str) -> String {
        format!("\"{}\"", id.replace('"', ""))
    }

    /// Sequelize's Postgres `escape` for a string literal.
    pub(crate) fn escape_literal(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''").replace('\0', "\\0"))
    }

    /// A side table named as a policy model: `<Owner>.<side>`
    /// ([`crate::side`]).
    pub(crate) fn side_ref(&self, model: &str) -> Option<&'a crate::side::SideTable> {
        let (owner, side) = model.split_once('.')?;
        self.registry.model(owner)?.sides.get(side)
    }

    /// The table of a model (its name when unknown, like Sequelize's host).
    pub(crate) fn table_name(&self, model: &str) -> String {
        if let Some(s) = self.side_ref(model) {
            return s.table.clone();
        }
        self.registry
            .model(model)
            .map(|m| m.table.clone())
            .unwrap_or_else(|| model.to_string())
    }

    /// `quoteTable(getTableName(model))`. A model's own schema
    /// (`options.schema`) wins over the compiler's.
    pub(crate) fn quote_model_table(&self, model: &str) -> String {
        if let Some(s) = self.side_ref(model) {
            return match &s.schema {
                Some(schema) => format!(
                    "{}.{}",
                    Self::quote_identifier(schema),
                    Self::quote_identifier(&s.table)
                ),
                None => Self::quote_identifier(&s.table),
            };
        }
        let m = self.registry.model(model);
        let schema = m
            .and_then(|m| m.schema.as_ref())
            .or(self.table_schema.as_ref());
        match (m, schema) {
            (Some(m), Some(schema)) => format!(
                "{}.{}",
                Self::quote_identifier(schema),
                Self::quote_identifier(&m.table)
            ),
            _ => Self::quote_identifier(&self.table_name(model)),
        }
    }

    fn column_name(&self, model: &str, field: &str) -> String {
        if let Some(s) = self.side_ref(model) {
            return s
                .fields
                .get(field)
                .map(|f| f.column.clone())
                .unwrap_or_else(|| field.to_string());
        }
        self.registry
            .model(model)
            .and_then(|m| m.field(field))
            .map(|f| f.column.clone())
            .unwrap_or_else(|| field.to_string())
    }

    fn col(&self, model: &str, attr: &str) -> String {
        Self::quote_identifier(&self.column_name(model, attr))
    }

    fn association(&self, model: &str, rel: &str) -> Option<Assoc> {
        let m = self.registry.model(model)?;
        let a = m.associations.get(rel)?;
        let target_pk = self
            .registry
            .model(&a.target)
            .map(|t| t.primary_key.clone())
            .unwrap_or_else(|| "id".into());
        let (source_key, target_key) = match a.kind {
            // the model layer keeps a belongsTo's target key in `source_key`
            RelationshipKind::BelongsTo => (m.primary_key.clone(), a.source_key.clone()),
            _ => (a.source_key.clone(), target_pk),
        };
        Some(Assoc {
            name: a.name.clone(),
            kind: a.kind,
            source: a.source.clone(),
            target: a.target.clone(),
            foreign_key: a.foreign_key.clone(),
            source_key,
            target_key,
        })
    }

    fn is_rls_model(&self, model: &str) -> bool {
        self.registry
            .model(model)
            .and_then(|m| m.definition.options.rls.as_ref())
            .map(|r| r.enabled)
            .unwrap_or(false)
    }

    /// The SQL type of a column (Sequelize's Postgres `toSql()`).
    fn column_type(&self, model: &str, attr: &str) -> Result<String, RlsError> {
        self.registry
            .model(model)
            .and_then(|m| m.field(attr))
            .and_then(|f| postgres_type(&f.data_type))
            .ok_or_else(|| {
                RlsError(format!(
                    "RLS policy: cannot tell the SQL type of '{model}.{attr}' for a relationship hop function."
                ))
            })
    }

    fn define_hop(&mut self, body: String, return_type: String) -> String {
        let name = format!(
            "{HOP_PREFIX}{}",
            &sha256_hex(&format!("{return_type}\n{body}"))[..16]
        );
        let qualified = format!(
            "{}.{}",
            Self::quote_identifier(&self.schema),
            Self::quote_identifier(&name)
        );
        self.hops
            .entry(name.clone())
            .or_insert_with(|| HopFunction {
                name,
                qualified: qualified.clone(),
                body,
                return_type,
                roles: IndexSet::new(),
            });
        qualified
    }

    // ----- compilation ------------------------------------------------------

    /// `compilePolicyExpression`: a `using` / `withCheck` value (a portable
    /// `where` or a SQL fragment) → SQL text.
    pub fn compile_expression(&mut self, model: &str, expr: &Value) -> Result<String, RlsError> {
        if is_sql_fragment(expr) {
            return Ok(fragment_text(expr));
        }
        let mut ctx = Ctx {
            n: 0,
            in_function: false,
        };
        let resolved = self.resolve_via_markers(expr, model)?;
        let table_ref = Self::quote_identifier(&self.table_name(model));
        self.compile_where(model, &resolved, &table_ref, &mut ctx)
    }

    /// `resolveViaMarkers`: `__via` → nested `is` / `some` quantifiers.
    fn resolve_via_markers(&self, where_: &Value, model: &str) -> Result<Value, RlsError> {
        let Value::Object(map) = where_ else {
            return Ok(where_.clone());
        };
        let mut out = Map::new();
        for (key, value) in map {
            let lower = key.to_lowercase();
            if LOGICAL.contains(&lower.as_str()) {
                let resolved = match value {
                    Value::Array(branches) => Value::Array(
                        branches
                            .iter()
                            .map(|b| self.resolve_via_markers(b, model))
                            .collect::<Result<_, _>>()?,
                    ),
                    other => self.resolve_via_markers(other, model)?,
                };
                out.insert(lower, resolved);
                continue;
            }
            if key == "__via" && is_via_marker(value) {
                let path: Vec<String> = value["path"]
                    .as_array()
                    .map(|p| p.iter().map(js_string).collect())
                    .unwrap_or_default();
                let (rel, resolved) = self.resolve_via_path(&path, &value["match"], model)?;
                out.insert(rel, resolved);
                continue;
            }
            if let Some((q, inner)) = parse_quantifier(value) {
                if let Some(assoc) = self.association(model, key) {
                    let inner =
                        self.resolve_via_markers(&Value::Object(inner.clone()), &assoc.target)?;
                    let mut node = Map::new();
                    node.insert(q.to_string(), inner);
                    out.insert(key.clone(), Value::Object(node));
                    continue;
                }
            }
            out.insert(key.clone(), value.clone());
        }
        Ok(Value::Object(out))
    }

    /// One `{rel: {is|some: …}}` entry for a non-empty path.
    fn resolve_via_path(
        &self,
        path: &[String],
        matcher: &Value,
        model: &str,
    ) -> Result<(String, Value), RlsError> {
        let rel = &path[0];
        let assoc = self.association(model, rel).ok_or_else(|| {
            RlsError(format!(
                "via path: relationship '{rel}' does not exist on model '{model}'."
            ))
        })?;
        let quantifier = match assoc.kind {
            RelationshipKind::BelongsTo | RelationshipKind::HasOne => "is",
            _ => "some",
        };
        let inner = if path.len() == 1 {
            matcher.clone()
        } else {
            let (k, v) = self.resolve_via_path(&path[1..], matcher, &assoc.target)?;
            let mut m = Map::new();
            m.insert(k, v);
            Value::Object(m)
        };
        let mut node = Map::new();
        node.insert(quantifier.to_string(), inner);
        Ok((rel.clone(), Value::Object(node)))
    }

    fn compile_where(
        &mut self,
        model: &str,
        where_: &Value,
        table_ref: &str,
        ctx: &mut Ctx,
    ) -> Result<String, RlsError> {
        if is_sql_fragment(where_) {
            return Ok(fragment_text(where_));
        }
        let mut parts: Vec<String> = Vec::new();
        for (key, value) in entries(where_) {
            let lower = key.to_lowercase();
            if LOGICAL.contains(&lower.as_str()) {
                match lower.as_str() {
                    "not" => {
                        let inner = self.compile_where(model, value, table_ref, ctx)?;
                        parts.push(format!("NOT ({inner})"));
                    }
                    op => {
                        let branches: Vec<&Value> = match value {
                            Value::Array(b) => b.iter().collect(),
                            other => vec![other],
                        };
                        let mut compiled = Vec::new();
                        for b in branches {
                            compiled.push(self.compile_where(model, b, table_ref, ctx)?);
                        }
                        let sep = if op == "and" { " AND " } else { " OR " };
                        parts.push(format!("({})", compiled.join(sep)));
                    }
                }
                continue;
            }

            if let Some((q, inner)) = parse_quantifier(value) {
                if let Some(assoc) = self.association(model, &key) {
                    let inner = Value::Object(inner.clone());
                    parts.push(self.compile_quantifier(&assoc, q, &inner, table_ref, ctx)?);
                    continue;
                }
            }

            // a side field (`ext.field`): the policy runs per table and
            // cannot join, so it reads the side row in an EXISTS
            if let Some(side) = self.registry.model(model).and_then(|m| m.side_of(&key)) {
                let own = key
                    .strip_prefix(&format!("{}.", side.name))
                    .unwrap_or(&key)
                    .to_string();
                let alias = Self::quote_identifier(&ctx.next());
                let mut inner = Map::new();
                inner.insert(own, value.clone());
                let side_model = format!("{model}.{}", side.name);
                let cond = self.compile_where(&side_model, &Value::Object(inner), &alias, ctx)?;
                parts.push(format!(
                    "EXISTS (SELECT 1 FROM {} AS {alias} WHERE {alias}.{} = {table_ref}.{} AND {cond})",
                    self.quote_model_table(&side_model),
                    Self::quote_identifier(&side.key),
                    Self::quote_identifier(&side.owner_key),
                ));
                continue;
            }

            let column = format!("{table_ref}.{}", self.col(model, &key));
            let is_op_object =
                matches!(value, Value::Object(_) | Value::Array(_)) && !is_setting(value);
            if !is_op_object {
                parts.push(format!("{column} = {}", compile_value(value)?));
                continue;
            }
            for (op, operand) in entries(value) {
                let op = op.as_str();
                match op {
                    "in" | "notIn" => {
                        let negation = if op == "notIn" { "NOT " } else { "" };
                        if let Value::Array(list) = operand {
                            let items: Vec<String> =
                                list.iter().map(compile_value).collect::<Result<_, _>>()?;
                            parts.push(format!("{column} {negation}IN ({})", items.join(", ")));
                        } else {
                            parts.push(format!(
                                "{column} {negation}= ANY({})",
                                compile_value(operand)?
                            ));
                        }
                    }
                    "eq" if is_setting(operand) && setting_type(operand).ends_with("[]") => {
                        parts.push(format!("{column} = ANY({})", setting_sql(operand)));
                    }
                    "eq" | "ne" | "gt" | "gte" | "lt" | "lte" => {
                        let sql_op = match op {
                            "eq" => "=",
                            "ne" => "<>",
                            "gt" => ">",
                            "gte" => ">=",
                            "lt" => "<",
                            _ => "<=",
                        };
                        parts.push(format!("{column} {sql_op} {}", compile_value(operand)?));
                    }
                    "is" | "isNot" => {
                        let not = if op == "isNot" { "NOT " } else { "" };
                        let v = if operand.is_null() {
                            "NULL".to_string()
                        } else {
                            compile_value(operand)?
                        };
                        parts.push(format!("{column} IS {not}{v}"));
                    }
                    "like" => parts.push(format!("{column} LIKE {}", compile_value(operand)?)),
                    "iLike" => parts.push(format!("{column} ILIKE {}", compile_value(operand)?)),
                    "between" => {
                        let Value::Array(pair) = operand else {
                            return Err(RlsError(format!(
                                "RLS policy on '{model}': between needs a [low, high] pair."
                            )));
                        };
                        let bound = |i: usize| match pair.get(i) {
                            Some(v) => compile_value(v),
                            None => Ok("NULL".to_string()),
                        };
                        parts.push(format!("{column} BETWEEN {} AND {}", bound(0)?, bound(1)?));
                    }
                    _ => {
                        return Err(RlsError(format!(
                            "RLS policy on '{model}': unsupported operator '{op}' cannot be compiled to a Postgres policy. \
                             Supported operators: eq, ne, gt, gte, lt, lte, in, notIn, is, isNot, like, iLike, between."
                        )))
                    }
                }
            }
        }
        Ok(match parts.len() {
            0 => "TRUE".to_string(),
            1 => parts.remove(0),
            _ => parts.join(" AND "),
        })
    }

    fn compile_quantifier(
        &mut self,
        assoc: &Assoc,
        quantifier: &str,
        inner: &Value,
        parent_ref: &str,
        ctx: &mut Ctx,
    ) -> Result<String, RlsError> {
        let many = assoc.kind.is_collection();
        let valid = if many {
            MANY_QUANTIFIERS.contains(&quantifier)
        } else {
            SINGLE_QUANTIFIERS.contains(&quantifier)
        };
        if !valid {
            return Err(RlsError(format!(
                "RLS policy: quantifier '{quantifier}' is not valid for {} relationship '{}'.",
                assoc.kind.as_str(),
                assoc.name
            )));
        }
        if assoc.kind == RelationshipKind::BelongsToMany {
            return Err(RlsError(format!(
                "RLS policy: belongsToMany relationship '{}' is not supported yet.",
                assoc.name
            )));
        }

        let target_table = self.quote_model_table(&assoc.target);
        let alias = Self::quote_identifier(&ctx.next());
        let is_belongs_to = assoc.kind == RelationshipKind::BelongsTo;
        let (parent_col, target_col) = if is_belongs_to {
            (
                self.col(&assoc.source, &assoc.foreign_key),
                self.col(&assoc.target, &assoc.target_key),
            )
        } else {
            (
                self.col(&assoc.source, &assoc.source_key),
                self.col(&assoc.target, &assoc.foreign_key),
            )
        };

        let is_empty = inner.as_object().map(|m| m.is_empty()).unwrap_or(true);
        let is_every = quantifier == "every";
        if is_every && is_empty {
            return Ok("TRUE".into());
        }

        let as_function = !ctx.in_function && self.reaches_rls(assoc, inner);
        let was_in_function = ctx.in_function;
        ctx.in_function = was_in_function || as_function;
        let inner_sql = if is_empty {
            None
        } else {
            Some(self.compile_where(&assoc.target, inner, &alias, ctx))
        };
        ctx.in_function = was_in_function;
        let inner_sql = inner_sql.transpose()?;

        let negate = quantifier == "none" || quantifier == "isNot" || is_every;
        let parent_col_ref = format!("{parent_ref}.{parent_col}");
        let condition = |s: &str| {
            if is_every {
                format!(" AND NOT COALESCE(({s}), FALSE)")
            } else {
                format!(" AND {s}")
            }
        };

        if as_function {
            let mut body = format!(
                "SELECT {alias}.{target_col} FROM {target_table} AS {alias} WHERE {alias}.{target_col} IS NOT NULL"
            );
            if let Some(s) = &inner_sql {
                body.push_str(&condition(s));
            }
            let key_attr = if is_belongs_to {
                &assoc.target_key
            } else {
                &assoc.foreign_key
            };
            let return_type = self.column_type(&assoc.target, key_attr)?;
            let f = self.define_hop(body, return_type);
            let member = format!("COALESCE({parent_col_ref} IN (SELECT * FROM {f}()), FALSE)");
            return Ok(if negate {
                format!("NOT {member}")
            } else {
                member
            });
        }

        let mut subquery = format!(
            "SELECT 1 FROM {target_table} AS {alias} WHERE {alias}.{target_col} = {parent_col_ref}"
        );
        if let Some(s) = &inner_sql {
            subquery.push_str(&condition(s));
        }
        Ok(if negate {
            format!("NOT EXISTS ({subquery})")
        } else {
            format!("EXISTS ({subquery})")
        })
    }

    /// Whether a hop, or any hop nested in its inner filter, reads a table
    /// with RLS enabled.
    fn reaches_rls(&self, assoc: &Assoc, inner: &Value) -> bool {
        self.is_rls_model(&assoc.target) || self.walk_reaches(&assoc.target, inner)
    }

    fn walk_reaches(&self, model: &str, where_: &Value) -> bool {
        entries(where_).into_iter().any(|(key, value)| {
            if LOGICAL.contains(&key.to_lowercase().as_str()) {
                let branches: Vec<&Value> = match value {
                    Value::Array(b) => b.iter().collect(),
                    other => vec![other],
                };
                return branches.into_iter().any(|b| {
                    matches!(b, Value::Object(_) | Value::Array(_)) && self.walk_reaches(model, b)
                });
            }
            match (parse_quantifier(value), self.association(model, &key)) {
                (Some((_, inner)), Some(assoc)) => {
                    self.reaches_rls(&assoc, &Value::Object(inner.clone()))
                }
                _ => false,
            }
        })
    }
}

/// `Object.keys(v)` with values: object entries, array indices.
fn entries(v: &Value) -> Vec<(String, &Value)> {
    match v {
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v)).collect(),
        Value::Array(a) => a
            .iter()
            .enumerate()
            .map(|(i, v)| (i.to_string(), v))
            .collect(),
        _ => Vec::new(),
    }
}

/// `parseQuantifier`: `{some: {…}}` (optionally with `__throughScope`).
fn parse_quantifier(v: &Value) -> Option<(&'static str, &Map<String, Value>)> {
    let m = v.as_object()?;
    if m.is_empty() || m.len() > 2 {
        return None;
    }
    let quantifier_of = |k: &str| {
        MANY_QUANTIFIERS
            .iter()
            .chain(SINGLE_QUANTIFIERS.iter())
            .find(|q| **q == k)
            .copied()
    };
    let quantifiers: Vec<&'static str> = m.keys().filter_map(|k| quantifier_of(k)).collect();
    if quantifiers.len() != 1 {
        return None;
    }
    if let Some(other) = m.keys().find(|k| quantifier_of(k).is_none()) {
        if other != THROUGH_SCOPE_KEY {
            return None;
        }
    }
    let q = quantifiers[0];
    match m.get(q) {
        Some(Value::Object(inner)) => Some((q, inner)),
        _ => None,
    }
}

fn is_via_marker(v: &Value) -> bool {
    matches!(v.get("path"), Some(Value::Array(p)) if !p.is_empty())
        && matches!(v.get("match"), Some(Value::Object(_) | Value::Array(_)))
        && v.is_object()
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn fragment_text(v: &Value) -> String {
    match v.get("text") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => js_string(other),
        None => "undefined".into(),
    }
}

fn setting_type(v: &Value) -> &str {
    v.get("type").and_then(Value::as_str).unwrap_or("")
}

/// `settingToSql`.
pub(crate) fn setting_sql(v: &Value) -> String {
    let name = v.get("name").and_then(Value::as_str).unwrap_or("undefined");
    let ty = setting_type(v);
    if ty.ends_with("[]") {
        format!("(SELECT string_to_array(nullif(current_setting('{name}', true), ''), ',')::{ty})")
    } else {
        format!("(SELECT nullif(current_setting('{name}', true), '')::{ty})")
    }
}

/// `compileValue`: a setting, `NULL`, a boolean, a number or a string literal.
fn compile_value(v: &Value) -> Result<String, RlsError> {
    if is_setting(v) {
        return Ok(setting_sql(v));
    }
    Ok(match v {
        Value::Null => "NULL".into(),
        Value::Bool(true) => "TRUE".into(),
        Value::Bool(false) => "FALSE".into(),
        Value::Number(n) => js_number(n),
        Value::String(s) => PolicyCompiler::escape_literal(s),
        other => return Err(RlsError(format!("Invalid value {other}"))),
    })
}

/// Sequelize's Postgres `toSql()` for a data type.
fn postgres_type(t: &DataType) -> Option<String> {
    let args: Vec<String> = t
        .args
        .iter()
        .map(|a| match a {
            Value::Number(n) => js_number(n),
            other => js_string(other),
        })
        .collect();
    let sized = |base: &str, default: &str| {
        if args.is_empty() {
            format!("{base}({default})")
        } else {
            format!("{base}({})", args.join(","))
        }
    };
    Some(match t.name.as_str() {
        "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "MEDIUMINT" => t.name.clone(),
        "STRING" => sized("VARCHAR", "255"),
        "CHAR" => sized("CHAR", "255"),
        "DECIMAL" if args.is_empty() => "DECIMAL".into(),
        "DECIMAL" => format!("DECIMAL({})", args.join(",")),
        "TEXT" | "CITEXT" | "UUID" | "BOOLEAN" | "FLOAT" | "REAL" | "TIME" | "JSON" | "JSONB" => {
            t.name.clone()
        }
        "DOUBLE" => "DOUBLE PRECISION".into(),
        "DATE" => "TIMESTAMP WITH TIME ZONE".into(),
        "DATEONLY" => "DATE".into(),
        "BLOB" => "BYTEA".into(),
        _ => return None,
    })
}

pub(crate) fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
