//! Role-based `scope` rules → RLS policy declarations (utilize's
//! `compileRlsPolicies`, RFC §6.3).
//!
//! The rules are the same JSON tree the runtime scope compiler reads
//! (`{ [role]: { scope: { [model]: leaf | { read, write, create, update, delete } } } }`),
//! so the database policy and the app-level filter say the same thing. A leaf
//! is `"deny"` (no policy), `"none"` / `"allow"` (`TRUE`), `{own}`, `{tenant}`,
//! `{group}`, `{via, match}`, `{any: […]}`, `{all: […]}` or `{not: leaf}`.
//! `$principal.<key>` values become `rls.setting(settings[key])` markers.

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use super::{setting_marker, sql, RlsError, RlsPolicyDeclaration, Roles};

const SCOPE_OPERATIONS: [&str; 5] = ["read", "write", "create", "update", "delete"];

/// `CompileRlsPoliciesOptions`.
pub struct CompileRlsPoliciesOptions<'a> {
    /// App role → database role (`(appRole) => "app_" + appRole`).
    pub db_role: &'a dyn Fn(&str) -> String,
    /// Principal key → setting name (`id` → `app.user_id`).
    pub settings: IndexMap<String, String>,
    /// Principal key → Postgres type; `uuid` (or `uuid[]` for `group`) when absent.
    pub setting_types: IndexMap<String, String>,
}

/// Compiled policies: `{ [model]: { [policyName]: declaration } }`.
pub type CompiledRules = IndexMap<String, IndexMap<String, RlsPolicyDeclaration>>;

/// `compileRlsPolicies(rules, options)`.
pub fn compile_rls_policies(
    rules: &Value,
    options: &CompileRlsPoliciesOptions<'_>,
) -> Result<CompiledRules, RlsError> {
    let mut result: CompiledRules = IndexMap::new();
    let Some(rules) = rules.as_object() else {
        return Ok(result);
    };
    for (role, role_rules) in rules {
        // a bare "deny" / "allow" role has no scope rules
        let Some(scope) = role_rules.as_object().and_then(|r| r.get("scope")) else {
            continue;
        };
        let Some(scope) = scope.as_object() else {
            continue;
        };
        let db_role = (options.db_role)(role);
        for (model, node) in scope {
            let policies = result.entry(model.clone()).or_default();
            let read = leaf_for_operation(node, "read");
            let create = leaf_for_operation(node, "create");
            let update = leaf_for_operation(node, "update");
            let delete = leaf_for_operation(node, "delete");
            let write = create.or(update).or(delete);

            let decl = |command: &str| RlsPolicyDeclaration {
                for_: Some(command.into()),
                to: Some(Roles::One(db_role.clone())),
                ..Default::default()
            };
            if let Some(using) = compile_some(read, options)? {
                let mut d = decl("select");
                d.using = Some(using);
                policies.insert(format!("{role}_read"), d);
            }
            if let Some(check) = compile_some(create.or(write), options)? {
                let mut d = decl("insert");
                d.with_check = Some(check);
                policies.insert(format!("{role}_insert"), d);
            }
            if let Some(using) = compile_some(update.or(write), options)? {
                let mut d = decl("update");
                d.using = Some(using);
                policies.insert(format!("{role}_update"), d);
            }
            if let Some(using) = compile_some(delete.or(write), options)? {
                let mut d = decl("delete");
                d.using = Some(using);
                policies.insert(format!("{role}_delete"), d);
            }
        }
    }
    Ok(result)
}

fn compile_some(
    leaf: Option<&Value>,
    options: &CompileRlsPoliciesOptions<'_>,
) -> Result<Option<Value>, RlsError> {
    match leaf {
        None => Ok(None),
        Some(Value::String(s)) if s == "deny" => Ok(None),
        Some(l) => compile_leaf(l, options),
    }
}

/// `leafForOperation`: the leaf a model's node gives one operation.
fn leaf_for_operation<'v>(node: &'v Value, operation: &str) -> Option<&'v Value> {
    let Some(map) = node.as_object() else {
        // a scalar node (`"deny"`, `"none"`, …) is the leaf for everything;
        // JSON has no `undefined`, so `null` stands in for "no rule"
        return if node.is_null() { None } else { Some(node) };
    };
    if !map.keys().any(|k| SCOPE_OPERATIONS.contains(&k.as_str())) {
        return Some(node);
    }
    if let Some(leaf) = map.get(operation).filter(|v| !v.is_null()) {
        return Some(leaf);
    }
    if operation != "read" {
        if let Some(leaf) = map.get("write").filter(|v| !v.is_null()) {
            return Some(leaf);
        }
    }
    None
}

/// `compileLeafToRlsWhere`.
fn compile_leaf(
    leaf: &Value,
    options: &CompileRlsPoliciesOptions<'_>,
) -> Result<Option<Value>, RlsError> {
    let map = match leaf {
        Value::String(s) if s == "none" || s == "allow" => return Ok(Some(sql("TRUE"))),
        Value::Object(m) => m,
        _ => return Ok(None),
    };
    let compare = |field: String, op: &str, setting: Value| {
        let mut inner = Map::new();
        inner.insert(op.to_string(), setting);
        let mut w = Map::new();
        w.insert(field, Value::Object(inner));
        Value::Object(w)
    };
    if let Some(r) = map.get("own") {
        let (field, from) = ref_of(r, "id");
        return Ok(Some(compare(
            field,
            "eq",
            make_setting(&from, options, false)?,
        )));
    }
    if let Some(r) = map.get("tenant") {
        let (field, from) = ref_of(r, "tenantId");
        return Ok(Some(compare(
            field,
            "eq",
            make_setting(&from, options, false)?,
        )));
    }
    if let Some(r) = map.get("group") {
        let (field, from) = ref_of(r, "groupIds");
        return Ok(Some(compare(
            field,
            "in",
            make_setting(&from, options, true)?,
        )));
    }
    if let Some(via) = map.get("via") {
        return compile_via(via, map.get("match"), options).map(Some);
    }
    for (key, op) in [("any", "or"), ("all", "and")] {
        if let Some(list) = map.get(key) {
            let mut branches = Vec::new();
            for entry in list.as_array().into_iter().flatten() {
                if let Some(w) = compile_leaf(entry, options)? {
                    branches.push(w);
                }
            }
            return Ok(match branches.len() {
                0 => None,
                1 => branches.pop(),
                _ => Some(json!({ op: branches })),
            });
        }
    }
    if let Some(inner) = map.get("not") {
        return Ok(compile_leaf(inner, options)?.map(|w| json!({ "not": w })));
    }
    Ok(None)
}

/// `refOf`: `"field"` or `{field, from?}` → (field, principal key).
fn ref_of(r: &Value, default_from: &str) -> (String, String) {
    match r {
        Value::String(s) => (s.clone(), default_from.to_string()),
        other => {
            let field = other
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or("undefined")
                .to_string();
            let from = other
                .get("from")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_from)
                .to_string();
            (field, from)
        }
    }
}

/// `compileViaToRlsWhere`: the same `__via` marker the engine's sugar emits.
fn compile_via(
    via: &Value,
    matcher: Option<&Value>,
    options: &CompileRlsPoliciesOptions<'_>,
) -> Result<Value, RlsError> {
    let path: Vec<Value> = via
        .as_str()
        .unwrap_or_default()
        .split('.')
        .map(|s| Value::String(s.to_string()))
        .collect();
    let mut m = Map::new();
    for (field, value) in matcher.and_then(Value::as_object).into_iter().flatten() {
        let eq = match value.as_str().and_then(|s| s.strip_prefix("$principal.")) {
            Some(key) => make_setting(key, options, false)?,
            None => value.clone(),
        };
        m.insert(field.clone(), json!({ "eq": eq }));
    }
    Ok(json!({ "__via": { "path": path, "match": m } }))
}

/// `makeSetting`.
fn make_setting(
    principal_key: &str,
    options: &CompileRlsPoliciesOptions<'_>,
    is_array: bool,
) -> Result<Value, RlsError> {
    let name = options
        .settings
        .get(principal_key)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            RlsError(format!(
                "compileRlsPolicies: principal key '{principal_key}' has no entry in 'settings'. \
                 Provide settings.{principal_key} = \"app.{principal_key}\" or similar."
            ))
        })?;
    let ty = options
        .setting_types
        .get(principal_key)
        .filter(|s| !s.is_empty())
        .map(String::as_str)
        .unwrap_or(if is_array { "uuid[]" } else { "uuid" });
    Ok(setting_marker(name, ty))
}
