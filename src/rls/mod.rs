//! Postgres row-level security, ported from gqlize (RFC `docs/rfc-row-security.md`
//! §6): policies declared on a model (`options.rls`), compiled to SQL text,
//! printed as the idempotent DDL `gqlize rls:sql` prints, and the statements a
//! request's transaction starts with.
//!
//! - [`compile`]: a portable `where` (with `rls.setting(…)` markers, SQL
//!   fragments, `__via` markers and relationship quantifiers) → a policy
//!   expression (gqlize's `compile-policy.ts`), including the `SECURITY
//!   DEFINER` hop functions for relationships into tables with RLS.
//! - [`rules`]: role-based `scope` rules → policy declarations (utilize's
//!   `compileRlsPolicies`).
//! - [`ddl`]: per-model `CREATE POLICY` text and the `rls:sql` script
//!   (`sync-row-security.ts`).
//! - [`runtime`]: `set_config(…, true)` / `SET LOCAL ROLE` per transaction, and
//!   the soft-delete flag (`rls.softDeleteFlag`).
//!
//! The output is byte-identical to gqlize's: `tests/rls.rs` compares it with
//! goldens the real gqlize wrote (`tests/rls/regen.sh`).

pub mod compile;
pub mod ddl;
pub mod rules;
pub mod runtime;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub use compile::{HopFunction, PolicyCompiler};
pub use ddl::{
    compile_model_policies, deleted_at_warnings, generate_rls_sql, CompiledPolicy, RlsSqlOptions,
};
pub use rules::{compile_rls_policies, CompileRlsPoliciesOptions};
pub use runtime::{RlsStatement, RlsTransaction, SettingValue};

/// An RLS problem: gqlize's `ScopeConfigurationError` (or plain `Error`), by
/// message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RlsError(pub String);

impl std::fmt::Display for RlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RlsError {}

/// Row-level security on a model (`options.rls`, RFC §6.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RlsOptions {
    /// `ENABLE ROW LEVEL SECURITY` on the table.
    #[serde(default)]
    pub enabled: bool,
    /// `FORCE ROW LEVEL SECURITY`, so the table owner is subject to it too.
    #[serde(default = "yes")]
    pub force: bool,
    /// Policies by key; the Postgres name is `<table>_<key>`.
    #[serde(default)]
    pub policies: IndexMap<String, RlsPolicyDeclaration>,
}

impl Default for RlsOptions {
    fn default() -> Self {
        RlsOptions {
            enabled: false,
            force: true,
            policies: IndexMap::new(),
        }
    }
}

impl RlsOptions {
    /// Enabled, forced, no policies yet.
    pub fn enabled() -> Self {
        RlsOptions {
            enabled: true,
            ..Default::default()
        }
    }

    /// Add a policy under `key`.
    pub fn policy(mut self, key: impl Into<String>, decl: RlsPolicyDeclaration) -> Self {
        self.policies.insert(key.into(), decl);
        self
    }

    /// Opt out of `FORCE ROW LEVEL SECURITY`.
    pub fn no_force(mut self) -> Self {
        self.force = false;
        self
    }
}

fn yes() -> bool {
    true
}

/// One policy (`RlsPolicyDeclaration`). `as` and `for` are kept as written,
/// like gqlize, which upper-cases them into the SQL.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RlsPolicyDeclaration {
    /// `permissive` (default) or `restrictive`.
    #[serde(rename = "as", default, skip_serializing_if = "Option::is_none")]
    pub as_: Option<String>,
    /// `all` (default), `select`, `insert`, `update` or `delete`.
    #[serde(rename = "for", default, skip_serializing_if = "Option::is_none")]
    pub for_: Option<String>,
    /// Role name(s); `public` by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Roles>,
    /// A portable `where` or a SQL fragment ([`sql`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub using: Option<Value>,
    /// Defaults to `using` for `all` / `insert` / `update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub with_check: Option<Value>,
}

impl RlsPolicyDeclaration {
    /// A policy for `command` (`all`, `select`, `insert`, `update`, `delete`).
    pub fn new(command: &str) -> Self {
        RlsPolicyDeclaration {
            for_: Some(command.to_string()),
            ..Default::default()
        }
    }

    pub fn restrictive(mut self) -> Self {
        self.as_ = Some("restrictive".into());
        self
    }

    pub fn to(mut self, roles: impl Into<Roles>) -> Self {
        self.to = Some(roles.into());
        self
    }

    pub fn using(mut self, expr: Value) -> Self {
        self.using = Some(expr);
        self
    }

    pub fn with_check(mut self, expr: Value) -> Self {
        self.with_check = Some(expr);
        self
    }
}

/// A policy's `to`: one role or several.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Roles {
    One(String),
    Many(Vec<String>),
}

impl From<&str> for Roles {
    fn from(s: &str) -> Self {
        Roles::One(s.to_string())
    }
}

impl From<String> for Roles {
    fn from(s: String) -> Self {
        Roles::One(s)
    }
}

impl From<Vec<String>> for Roles {
    fn from(v: Vec<String>) -> Self {
        Roles::Many(v)
    }
}

impl From<&[&str]> for Roles {
    fn from(v: &[&str]) -> Self {
        Roles::Many(v.iter().map(|s| s.to_string()).collect())
    }
}

impl Roles {
    pub(crate) fn list(&self) -> Vec<&str> {
        match self {
            Roles::One(s) => vec![s.as_str()],
            Roles::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

/// The types `rls.setting()` accepts (`ALLOWED_SETTING_TYPES`), in gqlize's
/// order. Each is cast inside `current_setting(…)`; array forms are split with
/// `string_to_array(…, ',')` first.
pub const ALLOWED_SETTING_TYPES: &[&str] = &[
    "text",
    "uuid",
    "integer",
    "int",
    "bigint",
    "boolean",
    "text[]",
    "uuid[]",
    "integer[]",
    "int[]",
    "bigint[]",
];

/// `[a-z_][a-z0-9_.]*`, case-insensitively: a custom setting name.
pub fn is_setting_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

/// `[a-z_][a-z0-9_]*`, case-insensitively: a role name the runtime accepts.
pub fn is_role_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `rls.setting(name, type)`: a reference to a Postgres setting inside a
/// policy, compiled to `(SELECT nullif(current_setting('<name>', true), '')::<type>)`.
pub fn setting(name: &str, ty: &str) -> Result<Value, RlsError> {
    if !is_setting_name(name) {
        return Err(RlsError(format!(
            "rls.setting: invalid setting name '{name}'. Names must match [a-z_][a-z0-9_.]* (e.g. 'app.user_id')."
        )));
    }
    let normalised: String = ty
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if !ALLOWED_SETTING_TYPES.contains(&normalised.as_str()) {
        return Err(RlsError(format!(
            "rls.setting: unsupported type '{ty}'. Allowed types: {}.",
            ALLOWED_SETTING_TYPES.join(", ")
        )));
    }
    Ok(setting_marker(name, &normalised))
}

/// The `{__rlsSetting, name, type}` marker, unvalidated.
pub(crate) fn setting_marker(name: &str, ty: &str) -> Value {
    json!({ "__rlsSetting": true, "name": name, "type": ty })
}

/// ``sql`…` ``: a raw SQL fragment, emitted verbatim.
pub fn sql(text: &str) -> Value {
    json!({ "__sqlFragment": true, "text": text })
}

/// Whether a value is an `rls.setting(…)` marker.
pub fn is_setting(v: &Value) -> bool {
    v.get("__rlsSetting") == Some(&Value::Bool(true)) && v.is_object()
}

/// Whether a value is a ``sql`…` `` fragment.
pub fn is_sql_fragment(v: &Value) -> bool {
    v.get("__sqlFragment") == Some(&Value::Bool(true)) && v.is_object()
}

/// JavaScript truthiness of a JSON value.
pub(crate) fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// A number the way JavaScript's `String(n)` writes it.
pub(crate) fn js_number(n: &serde_json::Number) -> String {
    if n.is_i64() || n.is_u64() {
        return n.to_string();
    }
    let f = n.as_f64().unwrap_or(0.0);
    if f == 0.0 {
        return "0".into();
    }
    let abs = f.abs();
    if (1e-6..1e21).contains(&abs) {
        if f == f.trunc() {
            format!("{f:.0}")
        } else {
            format!("{f}")
        }
    } else {
        // `1e21` → `1e+21`, `1.5e-7` → `1.5e-7`
        let s = format!("{f:e}");
        match s.split_once('e') {
            Some((m, e)) if !e.starts_with('-') => format!("{m}e+{e}"),
            _ => s,
        }
    }
}
