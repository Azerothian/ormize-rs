//! Running a request under RLS (RFC §6.5, §6.8): the statements a
//! transaction starts with, the soft-delete flag, and the defensive reset —
//! what gqlize's Sequelize adapter runs in `beginTransaction`
//! (`_applyRlsSettings` / `_resetRlsSettings`) and `rls/soft-delete-flag.ts`.
//!
//! Values are always bound (`set_config($1, $2, true)`), never interpolated;
//! the role is validated and double-quoted. Everything is transaction-scoped
//! (`true` / `LOCAL`): session-level `SET` would carry one request's identity
//! into the next user of a pooled connection. That also makes it safe behind
//! a pooler in transaction mode ([`crate::adapter::pooling`]), where
//! consecutive transactions of one client may run on different server
//! connections.

use super::{is_role_name, is_setting_name, js_number, RlsError};

/// One statement with its bound values (Postgres `$n` placeholders).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RlsStatement {
    pub sql: String,
    pub values: Vec<String>,
}

impl RlsStatement {
    fn new(sql: &str, values: Vec<String>) -> Self {
        RlsStatement {
            sql: sql.to_string(),
            values,
        }
    }

    /// As an adapter statement (values bound as text).
    pub fn to_stmt(&self) -> crate::adapter::Stmt {
        crate::adapter::Stmt::new(
            self.sql.clone(),
            self.values
                .iter()
                .cloned()
                .map(|v| sea_query::Value::String(Some(v)))
                .collect(),
        )
    }

    /// As a SeaORM statement for a Postgres connection.
    #[cfg(feature = "sea-orm")]
    pub fn to_statement(&self) -> sea_orm::Statement {
        sea_orm::Statement::from_sql_and_values(
            sea_orm::DbBackend::Postgres,
            self.sql.clone(),
            self.values.iter().cloned().map(sea_query::Value::from),
        )
    }
}

/// A setting's value. Arrays are comma-joined, everything else is written as
/// JavaScript's `String(value)` would.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingValue {
    Text(String),
    Number(serde_json::Number),
    Bool(bool),
    List(Vec<SettingValue>),
    /// JSON `null` (`"null"` alone, empty inside a list).
    Null,
}

impl SettingValue {
    /// The text `set_config` receives.
    pub fn render(&self) -> String {
        match self {
            SettingValue::List(items) => items
                .iter()
                .map(|i| match i {
                    SettingValue::Null => String::new(),
                    other => other.render(),
                })
                .collect::<Vec<_>>()
                .join(","),
            SettingValue::Text(s) => s.clone(),
            SettingValue::Number(n) => js_number(n),
            SettingValue::Bool(b) => b.to_string(),
            SettingValue::Null => "null".into(),
        }
    }
}

impl From<&str> for SettingValue {
    fn from(s: &str) -> Self {
        SettingValue::Text(s.to_string())
    }
}

impl From<String> for SettingValue {
    fn from(s: String) -> Self {
        SettingValue::Text(s)
    }
}

impl From<bool> for SettingValue {
    fn from(b: bool) -> Self {
        SettingValue::Bool(b)
    }
}

impl From<i64> for SettingValue {
    fn from(n: i64) -> Self {
        SettingValue::Number(n.into())
    }
}

impl From<i32> for SettingValue {
    fn from(n: i32) -> Self {
        SettingValue::Number(n.into())
    }
}

impl From<u64> for SettingValue {
    fn from(n: u64) -> Self {
        SettingValue::Number(n.into())
    }
}

impl From<f64> for SettingValue {
    fn from(n: f64) -> Self {
        serde_json::Number::from_f64(n)
            .map(SettingValue::Number)
            .unwrap_or_else(|| SettingValue::Text("NaN".into()))
    }
}

impl From<uuid::Uuid> for SettingValue {
    fn from(u: uuid::Uuid) -> Self {
        SettingValue::Text(u.to_string())
    }
}

impl<T: Into<SettingValue>> From<Vec<T>> for SettingValue {
    fn from(v: Vec<T>) -> Self {
        SettingValue::List(v.into_iter().map(Into::into).collect())
    }
}

impl From<serde_json::Value> for SettingValue {
    fn from(v: serde_json::Value) -> Self {
        use serde_json::Value;
        match v {
            Value::Null => SettingValue::Null,
            Value::Bool(b) => SettingValue::Bool(b),
            Value::Number(n) => SettingValue::Number(n),
            Value::String(s) => SettingValue::Text(s),
            Value::Array(a) => SettingValue::List(a.into_iter().map(Into::into).collect()),
            Value::Object(_) => SettingValue::Text("[object Object]".into()),
        }
    }
}

/// Check an adapter's `bypassRole` and `softDeleteFlag` (gqlize validates
/// them when the adapter is built).
pub fn validate_config(
    bypass_role: Option<&str>,
    soft_delete_flag: Option<&str>,
) -> Result<(), RlsError> {
    if let Some(r) = bypass_role.filter(|r| !is_role_name(r)) {
        return Err(RlsError(format!(
            "SequelizeAdapter rls.bypassRole: invalid role name '{r}'. Role names must match [a-z_][a-z0-9_]*."
        )));
    }
    if let Some(f) = soft_delete_flag.filter(|f| !is_setting_name(f)) {
        return Err(RlsError(format!(
            "SequelizeAdapter rls.softDeleteFlag: invalid setting name '{f}'. Names must match [a-z_][a-z0-9_.]*."
        )));
    }
    Ok(())
}

/// One transaction opened with a request's settings and role.
#[derive(Debug, Clone)]
pub struct RlsTransaction {
    identity: bool,
    soft_delete_flag: Option<String>,
    flag_raised: bool,
}

impl RlsTransaction {
    /// The statements to run first in a transaction: `set_config(name,
    /// value, true)` per setting, then `SET LOCAL ROLE`. `role: None` (no
    /// identity) still applies the settings, but the transaction carries no
    /// identity: [`has_identity`](Self::has_identity) is false and the soft
    /// delete flag is never raised. `soft_delete_flag` is the adapter's
    /// `rls.softDeleteFlag`.
    pub fn begin<I, K, V>(
        settings: I,
        role: Option<&str>,
        soft_delete_flag: Option<&str>,
    ) -> Result<(RlsTransaction, Vec<RlsStatement>), RlsError>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: Into<SettingValue>,
    {
        let settings: Vec<(String, SettingValue)> = settings
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.into()))
            .collect();
        if let Some((name, _)) = settings.iter().find(|(n, _)| !is_setting_name(n)) {
            return Err(RlsError(format!(
                "RLS setting name '{name}' is invalid. Names must match [a-z_][a-z0-9_.]*."
            )));
        }
        let mut statements: Vec<RlsStatement> = settings
            .iter()
            .map(|(name, value)| {
                RlsStatement::new(
                    "SELECT set_config($1, $2, true)",
                    vec![name.clone(), value.render()],
                )
            })
            .collect();
        if let Some(role) = role {
            if !is_role_name(role) {
                return Err(RlsError(format!(
                    "RLS role name '{role}' is invalid. Role names must match [a-z_][a-z0-9_]*."
                )));
            }
            statements.push(RlsStatement::new(
                &format!("SET LOCAL ROLE \"{role}\""),
                vec![],
            ));
        }
        Ok((
            RlsTransaction {
                identity: role.is_some(),
                soft_delete_flag: soft_delete_flag.map(str::to_string),
                flag_raised: false,
            },
            statements,
        ))
    }

    /// Whether the transaction runs as a request's role, so the database
    /// enforces its policies.
    pub fn has_identity(&self) -> bool {
        self.identity
    }

    /// Before the first soft delete, restore or hard delete of a paranoid
    /// model, and the first read of deleted rows: `set_config(flag, 'on',
    /// true)`, once per transaction, and only with an identity and a
    /// configured flag (RFC §6.8).
    pub fn raise_soft_delete_flag(&mut self) -> Option<RlsStatement> {
        let flag = self.soft_delete_flag.as_ref()?;
        if !self.identity || self.flag_raised {
            return None;
        }
        self.flag_raised = true;
        Some(RlsStatement::new(
            "SELECT set_config($1, 'on', true)",
            vec![flag.clone()],
        ))
    }
}

/// Before commit / rollback, defence in depth (both are transaction-scoped
/// anyway): `RESET ROLE`, then each setting back to `''`.
///
/// Run them inside the transaction, before it ends: they act on that
/// transaction's own server connection, so they are harmless behind a
/// pooler in transaction mode (PgBouncer, Supavisor) and nothing depends on
/// them. Never run them after the transaction, as statements of their own:
/// behind such a pooler they would reach whichever server connection is
/// free, not the one the transaction used. Isolation between requests
/// comes from `set_config(…, true)` and `SET LOCAL ROLE` ending with the
/// transaction, not from this reset.
pub fn reset_statements<I, K>(setting_names: I) -> Vec<RlsStatement>
where
    I: IntoIterator<Item = K>,
    K: AsRef<str>,
{
    std::iter::once(RlsStatement::new("RESET ROLE", vec![]))
        .chain(setting_names.into_iter().map(|n| {
            RlsStatement::new(
                "SELECT set_config($1, '', true)",
                vec![n.as_ref().to_string()],
            )
        }))
        .collect()
}

/// The role for a request context.
pub type RoleFn = std::sync::Arc<dyn Fn(&serde_json::Value) -> Option<String> + Send + Sync>;

/// The settings for a request context.
pub type SettingsFn =
    std::sync::Arc<dyn Fn(&serde_json::Value) -> Vec<(String, SettingValue)> + Send + Sync>;

/// How a request's identity reaches Postgres row-level security (the
/// sequelize adapter's `rls` options): the role to `SET LOCAL ROLE` to and
/// the settings to `set_config`, from the request context.
#[derive(Clone)]
pub struct RlsConfig {
    /// The database role for a request; `None`: no identity (the policies
    /// then see the connection role).
    pub role: RoleFn,
    /// The settings (`app.user_id` ...) policies read with `rls.setting`.
    pub settings: SettingsFn,
    /// `rls.softDeleteFlag`.
    pub soft_delete_flag: Option<String>,
}

impl std::fmt::Debug for RlsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RlsConfig")
            .field("soft_delete_flag", &self.soft_delete_flag)
            .finish()
    }
}

impl RlsConfig {
    /// The identity a request reads RLS models as (its role and settings):
    /// part of a cached read's key, so requests that see different rows never
    /// share an entry (ormize `rlsIdentity`).
    pub fn identity(&self, context: &serde_json::Value) -> String {
        let settings: Vec<(String, String)> = (self.settings)(context)
            .into_iter()
            .map(|(k, v)| (k.to_string(), format!("{v:?}")))
            .collect();
        serde_json::json!([(self.role)(context), settings]).to_string()
    }

    /// Open a transaction on `conn` with a request's settings and role
    /// applied (RFC §6.5).
    pub async fn begin(
        &self,
        conn: &dyn crate::adapter::Connection,
        context: &serde_json::Value,
    ) -> Result<Box<dyn crate::adapter::Transaction>, crate::OrmError> {
        let role = (self.role)(context);
        let (_, statements) = RlsTransaction::begin(
            (self.settings)(context),
            role.as_deref(),
            self.soft_delete_flag.as_deref(),
        )
        .map_err(|e| crate::OrmError::msg(e.0))?;
        let txn = conn.begin().await?;
        for st in statements {
            txn.execute(st.to_stmt()).await?;
        }
        Ok(txn)
    }
}
