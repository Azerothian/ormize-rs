//! Policy DDL (gqlize's `ormize-adapter-sequelize/src/rls/sync-row-security.ts`):
//! `compileModelPolicies`, and `generateRlsSql`, the idempotent script
//! `gqlize rls:sql` prints (`DO` blocks that check the catalogs, then create,
//! alter or drop+create).
//!
//! `syncRowSecurity` (reconciling against a live `pg_policy`) is not ported;
//! running the script this module prints does the same reconciliation inside
//! Postgres.

use serde::Serialize;
use serde_json::Value;

use crate::model::{Model, Registry};

use super::compile::{sha256_hex, HopFunction, PolicyCompiler};
use super::{is_sql_fragment, truthy, RlsError, RlsOptions, RlsPolicyDeclaration, Roles};

const ADVISORY_LOCK_KEY: i64 = -7291834650;
const MANAGED_PREFIX: &str = "gqlize:managed:";
const TABLE_MARKER: &str = "gqlize:rls";
const HOP_COMMENT_PREFIX: &str = "gqlize:hop:";

/// One compiled policy (`CompiledPolicy`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompiledPolicy {
    /// The quoted table.
    pub table: String,
    /// The policy name, `<table>_<key>`, unquoted.
    pub name: String,
    /// `PERMISSIVE` or `RESTRICTIVE`.
    #[serde(rename = "as")]
    pub as_: String,
    /// `ALL`, `SELECT`, `INSERT`, `UPDATE` or `DELETE`.
    #[serde(rename = "for")]
    pub for_: String,
    /// The `TO` list.
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub using: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub with_check: Option<String>,
    /// SHA-256 (hex) of `sql`, kept in the policy's comment.
    pub hash: String,
    /// The full `CREATE POLICY` statement.
    pub sql: String,
}

/// Options for [`generate_rls_sql`].
#[derive(Debug, Clone, Default)]
pub struct RlsSqlOptions {
    /// `CREATE ROLE … NOLOGIN` for every role a policy names, when missing.
    pub manage_roles: bool,
    /// Who owns hop functions (the adapter's `rls.bypassRole`); the
    /// connection's role when absent. Must be a superuser or `BYPASSRLS`.
    pub function_owner: Option<String>,
    /// The schema the tables are in (Sequelize's `options.schema`); `None`
    /// is gqlize's default: unqualified tables, hop functions in `public`.
    pub schema: Option<String>,
}

/// A model with `options.rls` (`RlsModel`), or a side table with its own
/// (`<Owner>.<side>`).
struct RlsModel<'a> {
    def_name: String,
    table: &'a str,
    /// The model's own schema (`options.schema`), when it has one.
    schema: Option<&'a str>,
    rls: &'a RlsOptions,
    model: &'a Model,
}

/// `extractRlsModels`: every model that declares `options.rls`, in order.
fn extract_rls_models(registry: &Registry) -> Vec<RlsModel<'_>> {
    let mut out = Vec::new();
    for m in registry.models.values() {
        if let Some(rls) = m.definition.options.rls.as_ref() {
            out.push(RlsModel {
                def_name: m.name.clone(),
                table: &m.table,
                schema: m.schema.as_deref(),
                rls,
                model: m,
            });
        }
        // its side tables' own policies (`<Owner>.<side>` to the compiler)
        for s in m.sides.values() {
            if let Some(rls) = s.rls.as_ref() {
                out.push(RlsModel {
                    def_name: format!("{}.{}", m.name, s.name),
                    table: &s.table,
                    schema: s.schema.as_deref(),
                    rls,
                    model: m,
                });
            }
        }
    }
    out
}

/// `compileModelPolicies`: every policy of one model.
pub fn compile_model_policies(
    compiler: &mut PolicyCompiler<'_>,
    model: &str,
    table: &str,
    rls: &RlsOptions,
) -> Result<Vec<CompiledPolicy>, RlsError> {
    rls.policies
        .iter()
        .map(|(key, decl)| compile_single_policy(compiler, model, table, key, decl))
        .collect()
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

fn compile_single_policy(
    compiler: &mut PolicyCompiler<'_>,
    model: &str,
    table: &str,
    key: &str,
    decl: &RlsPolicyDeclaration,
) -> Result<CompiledPolicy, RlsError> {
    let name = format!("{table}_{key}");
    let as_ = non_empty(&decl.as_).unwrap_or("permissive").to_uppercase();
    let for_lower = non_empty(&decl.for_).unwrap_or("all").to_lowercase();
    let for_ = non_empty(&decl.for_).unwrap_or("all").to_uppercase();
    let to = format_roles(decl.to.as_ref());

    let present = |v: &Option<Value>| v.as_ref().filter(|v| truthy(v)).cloned();
    let using_decl = present(&decl.using);
    let check_decl = present(&decl.with_check);

    let mut using = None;
    if for_lower != "insert" {
        if let Some(u) = &using_decl {
            using = Some(compiler.compile_expression(model, u)?);
        }
    }
    let mut with_check = None;
    if matches!(for_lower.as_str(), "all" | "insert" | "update") {
        if let Some(c) = check_decl.as_ref().or(using_decl.as_ref()) {
            with_check = Some(compiler.compile_expression(model, c)?);
        }
    }

    let table_sql = compiler.quote_model_table(model);
    let mut sql = format!(
        "CREATE POLICY {} ON {table_sql} AS {as_} FOR {for_} TO {to}",
        PolicyCompiler::quote_identifier(&name)
    );
    if let Some(u) = using.as_ref().filter(|s| !s.is_empty()) {
        sql.push_str(&format!(" USING ({u})"));
    }
    if let Some(c) = with_check.as_ref().filter(|s| !s.is_empty()) {
        sql.push_str(&format!(" WITH CHECK ({c})"));
    }
    Ok(CompiledPolicy {
        table: table_sql,
        name,
        as_,
        for_,
        to,
        using,
        with_check,
        hash: sha256_hex(&sql),
        sql,
    })
}

/// `formatRoles`.
fn format_roles(to: Option<&Roles>) -> String {
    let roles = match to {
        None => return "PUBLIC".into(),
        Some(Roles::One(s)) if s.is_empty() => return "PUBLIC".into(),
        Some(r) => r.list(),
    };
    roles
        .iter()
        .map(|r| {
            if r.to_lowercase() == "public" {
                "PUBLIC".to_string()
            } else {
                format!("\"{r}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `compileAll`: every enabled model's policies, noting which roles call each
/// hop function.
fn compile_all(
    compiler: &mut PolicyCompiler<'_>,
    models: &[RlsModel<'_>],
) -> Result<Vec<Option<Vec<CompiledPolicy>>>, RlsError> {
    let mut out = Vec::new();
    for m in models {
        if !m.rls.enabled {
            out.push(None);
            continue;
        }
        let compiled = compile_model_policies(compiler, &m.def_name, m.table, m.rls)?;
        for policy in &compiled {
            for f in compiler.hops.values_mut() {
                if policy.sql.contains(&f.qualified) {
                    for role in policy.to.split(", ") {
                        f.roles.insert(role.to_string());
                    }
                }
            }
        }
        out.push(Some(compiled));
    }
    Ok(out)
}

/// `'"table"'::regclass`, or `'"schema"."table"'::regclass` for a model
/// with its own schema.
fn regclass(schema: Option<&str>, table: &str) -> String {
    match schema {
        Some(s) => format!(
            "'{}'::regclass",
            qualified(Some(s), table).replace('\'', "''")
        ),
        None => format!("'\"{table}\"'::regclass"),
    }
}

/// The quoted table: `"schema"."table"` for a model with its own schema.
/// A model without one is left unqualified, as gqlize prints it (even with
/// [`RlsSqlOptions::schema`]).
fn qualified(schema: Option<&str>, table: &str) -> String {
    let qi = PolicyCompiler::quote_identifier;
    match schema {
        Some(s) => format!("{}.{}", qi(s), qi(table)),
        None => qi(table),
    }
}

fn sorted_roles(f: &HopFunction) -> Vec<String> {
    let mut roles: Vec<String> = f.roles.iter().cloned().collect();
    roles.sort();
    roles
}

fn hop_create_sql(compiler: &PolicyCompiler<'_>, f: &HopFunction) -> String {
    format!(
        "CREATE FUNCTION {}() RETURNS SETOF {} LANGUAGE sql STABLE SECURITY DEFINER \
         SET search_path = pg_catalog, {}, pg_temp AS $gqlize_rls$ {} $gqlize_rls$",
        f.qualified,
        f.return_type,
        PolicyCompiler::quote_identifier(&compiler.schema),
        f.body
    )
}

fn hop_comment(owner: Option<&str>, f: &HopFunction) -> String {
    let roles = sorted_roles(f).join(",");
    format!(
        "{HOP_COMMENT_PREFIX}{}",
        &sha256_hex(&format!("{}|{roles}", owner.unwrap_or("")))[..16]
    )
}

fn hop_access_sql(owner: Option<&str>, f: &HopFunction) -> Vec<String> {
    let mut sql = Vec::new();
    if let Some(o) = owner {
        sql.push(format!(
            "ALTER FUNCTION {}() OWNER TO {}",
            f.qualified,
            PolicyCompiler::quote_identifier(o)
        ));
    }
    sql.push(format!(
        "REVOKE ALL ON FUNCTION {}() FROM PUBLIC",
        f.qualified
    ));
    sql.push(format!(
        "GRANT EXECUTE ON FUNCTION {}() TO {}",
        f.qualified,
        sorted_roles(f).join(", ")
    ));
    sql.push(format!(
        "COMMENT ON FUNCTION {}() IS '{}'",
        f.qualified,
        hop_comment(owner, f)
    ));
    sql
}

fn owner_bypasses_rls(owner: Option<&str>) -> String {
    format!(
        "SELECT rolsuper OR rolbypassrls AS ok FROM pg_roles WHERE rolname = {}",
        owner
            .map(PolicyCompiler::escape_literal)
            .unwrap_or_else(|| "current_user".into())
    )
}

fn hop_owner_error(owner: Option<&str>) -> String {
    let who = match owner {
        Some(o) => format!("role '{o}' (rls.bypassRole)"),
        None => "the connection's role".into(),
    };
    format!(
        "RLS policies here follow relationships into tables that have RLS themselves, which gqlize runs through \
         SECURITY DEFINER functions (a policy reading its own table, or a table whose policy reads back, is \
         otherwise infinite recursion in Postgres). Their owner, {who}, \
         must be a superuser or have BYPASSRLS. Set the adapter's rls.bypassRole to such a role."
    )
}

/// `collectRoles`: every non-public role a policy of an enabled model names.
fn collect_roles(models: &[RlsModel<'_>]) -> Vec<String> {
    let mut roles: indexmap::IndexSet<String> = indexmap::IndexSet::new();
    for m in models.iter().filter(|m| m.rls.enabled) {
        for decl in m.rls.policies.values() {
            let list = match &decl.to {
                None => continue,
                Some(Roles::One(s)) if s.is_empty() => continue,
                Some(r) => r.list(),
            };
            for r in list {
                if r.to_lowercase() != "public" {
                    roles.insert(r.to_string());
                }
            }
        }
    }
    roles.into_iter().collect()
}

/// `generateRlsSql`: idempotent DDL for every RLS model of `registry`, no
/// database needed (`gqlize rls:sql`).
pub fn generate_rls_sql(registry: &Registry, options: &RlsSqlOptions) -> Result<String, RlsError> {
    let mut compiler = PolicyCompiler::new(registry, options.schema.as_deref());
    let models = extract_rls_models(registry);
    let owner = options.function_owner.as_deref();
    let esc = PolicyCompiler::escape_literal;
    let qi = PolicyCompiler::quote_identifier;
    let mut lines: Vec<String> = vec![
        "-- Generated by gqlize rls:sql".into(),
        "-- Idempotent: safe to run multiple times.".into(),
        String::new(),
        "BEGIN;".into(),
        format!("SELECT pg_advisory_xact_lock({ADVISORY_LOCK_KEY});"),
        String::new(),
    ];

    if options.manage_roles {
        for role in collect_roles(&models) {
            lines.push("DO $$ BEGIN".into());
            lines.push(format!(
                "  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = {}) THEN",
                esc(&role)
            ));
            lines.push(format!("    CREATE ROLE \"{role}\" NOLOGIN;"));
            lines.push("  END IF;".into());
            lines.push("END $$;".into());
            lines.push(String::new());
        }
    }

    let compiled = compile_all(&mut compiler, &models)?;
    if !compiler.hops.is_empty() {
        lines.push("DO $$ BEGIN".into());
        lines.push(format!(
            "  IF NOT COALESCE(({}), FALSE) THEN",
            owner_bypasses_rls(owner)
        ));
        lines.push(format!(
            "    RAISE EXCEPTION {};",
            esc(&hop_owner_error(owner))
        ));
        lines.push("  END IF;".into());
        lines.push("END $$;".into());
        lines.push(String::new());
    }
    for f in compiler.hops.values() {
        let proc = esc(&format!("{}()", f.qualified));
        lines.push("DO $gqlize_do$ DECLARE".into());
        lines.push("  _g RECORD;".into());
        lines.push("BEGIN".into());
        lines.push(format!("  IF to_regprocedure({proc}) IS NULL THEN"));
        lines.push(format!("    {};", hop_create_sql(&compiler, f)));
        lines.push("  END IF;".into());
        lines.push("  FOR _g IN SELECT DISTINCT a.grantee::regrole::text AS grantee FROM pg_proc p, aclexplode(p.proacl) a".into());
        lines.push(format!(
            "    WHERE p.oid = to_regprocedure({proc}) AND a.grantee <> 0 AND a.grantee <> p.proowner LOOP"
        ));
        lines.push(format!(
            "    EXECUTE format('REVOKE ALL ON FUNCTION {}() FROM %s', _g.grantee);",
            f.qualified.replace('\'', "''")
        ));
        lines.push("  END LOOP;".into());
        for s in hop_access_sql(owner, f) {
            lines.push(format!("  {s};"));
        }
        lines.push("END $gqlize_do$;".into());
        lines.push(String::new());
    }

    for (m, policies) in models.iter().zip(&compiled) {
        let Some(policies) = policies else { continue };
        let qt = qualified(m.schema, m.table);
        let rc = regclass(m.schema, m.table);

        lines.push("DO $$ BEGIN".into());
        lines.push(format!(
            "  IF NOT (SELECT relrowsecurity FROM pg_class WHERE oid = {rc}) THEN"
        ));
        lines.push(format!("    ALTER TABLE {qt} ENABLE ROW LEVEL SECURITY;"));
        lines.push("  END IF;".into());
        lines.push("END $$;".into());
        lines.push(String::new());

        if m.rls.force {
            lines.push("DO $$ BEGIN".into());
            lines.push(format!(
                "  IF NOT (SELECT relforcerowsecurity FROM pg_class WHERE oid = {rc}) THEN"
            ));
            lines.push(format!("    ALTER TABLE {qt} FORCE ROW LEVEL SECURITY;"));
            lines.push("  END IF;".into());
            lines.push("END $$;".into());
            lines.push(String::new());
        }

        let marker = format!("{}__gqlize_rls_marker", m.table);
        lines.push("DO $$ BEGIN".into());
        lines.push(format!(
            "  IF EXISTS (SELECT 1 FROM pg_policy WHERE polrelid = {rc} AND polname = {} AND polpermissive) THEN",
            esc(&marker)
        ));
        lines.push(format!("    DROP POLICY {} ON {qt};", qi(&marker)));
        lines.push("  END IF;".into());
        lines.push(format!(
            "  IF NOT EXISTS (SELECT 1 FROM pg_policy WHERE polrelid = {rc} AND polname = {}) THEN",
            esc(&marker)
        ));
        lines.push(format!(
            "    CREATE POLICY {} ON {qt} AS RESTRICTIVE FOR ALL TO PUBLIC USING (TRUE) WITH CHECK (TRUE);",
            qi(&marker)
        ));
        lines.push(format!(
            "    COMMENT ON POLICY {} ON {qt} IS '{TABLE_MARKER}';",
            qi(&marker)
        ));
        lines.push("  END IF;".into());
        lines.push("END $$;".into());
        lines.push(String::new());

        for policy in policies {
            lines.push(generate_policy_ddl(policy, m.schema, m.table));
            lines.push(String::new());
        }

        let mut declared: indexmap::IndexSet<&str> =
            policies.iter().map(|p| p.name.as_str()).collect();
        declared.insert(&marker);
        lines.push(format!("-- Remove stale managed policies on {}", m.table));
        lines.push("DO $$ DECLARE".into());
        lines.push("  _pol RECORD;".into());
        lines.push("BEGIN".into());
        lines.push("  FOR _pol IN".into());
        lines.push("    SELECT p.polname, d.description FROM pg_policy p".into());
        lines.push("    LEFT JOIN pg_description d ON d.objoid = p.oid AND d.classoid = 'pg_policy'::regclass".into());
        lines.push(format!("    WHERE p.polrelid = {rc}"));
        lines.push("  LOOP".into());
        lines.push(format!("    IF _pol.description LIKE '{MANAGED_PREFIX}%'"));
        let names: Vec<String> = declared.iter().map(|n| esc(n)).collect();
        lines.push(format!(
            "       AND _pol.polname NOT IN ({}) THEN",
            names.join(", ")
        ));
        lines.push(format!(
            "      EXECUTE format('DROP POLICY %I ON {qt}', _pol.polname);"
        ));
        lines.push("    END IF;".into());
        lines.push("  END LOOP;".into());
        lines.push("END $$;".into());
        lines.push(String::new());
    }

    let keep: Vec<String> = compiler.hops.keys().map(|n| esc(n)).collect();
    lines.push("DO $$ DECLARE".into());
    lines.push("  _f RECORD;".into());
    lines.push("BEGIN".into());
    lines.push(
        "  FOR _f IN SELECT p.proname FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace"
            .into(),
    );
    let keep_clause = if keep.is_empty() {
        String::new()
    } else {
        format!(" AND p.proname NOT IN ({})", keep.join(", "))
    };
    lines.push(format!(
        "    WHERE n.nspname = {} AND p.proname LIKE 'gqlize\\_rls\\_%'{keep_clause} LOOP",
        esc(&compiler.schema)
    ));
    lines.push(format!(
        "    EXECUTE format('DROP FUNCTION %I.%I()', {}, _f.proname);",
        esc(&compiler.schema)
    ));
    lines.push("  END LOOP;".into());
    lines.push("END $$;".into());
    lines.push(String::new());
    lines.push("COMMIT;".into());
    Ok(lines.join("\n"))
}

/// `generatePolicyDdl`: one policy's create / leave / alter / drop+create block.
fn generate_policy_ddl(policy: &CompiledPolicy, schema: Option<&str>, table: &str) -> String {
    let qt = qualified(schema, table);
    let qn = PolicyCompiler::quote_identifier(&policy.name);
    let escaped_name = PolicyCompiler::escape_literal(&policy.name);
    let escaped_table = PolicyCompiler::escape_literal(table);
    let comment = format!("{MANAGED_PREFIX}{}", policy.hash);
    let cmd = match policy.for_.as_str() {
        "SELECT" => "r",
        "INSERT" => "a",
        "UPDATE" => "w",
        "DELETE" => "d",
        _ => "*",
    };
    let permissive = if policy.as_ == "PERMISSIVE" {
        "true"
    } else {
        "false"
    };
    let mut alter = format!("ALTER POLICY {qn} ON {qt} TO {}", policy.to);
    if let Some(u) = policy.using.as_ref().filter(|s| !s.is_empty()) {
        alter.push_str(&format!(" USING ({u})"));
    }
    if let Some(c) = policy.with_check.as_ref().filter(|s| !s.is_empty()) {
        alter.push_str(&format!(" WITH CHECK ({c})"));
    }
    [
        "DO $$ DECLARE".to_string(),
        "  _existing RECORD;".into(),
        "BEGIN".into(),
        "  SELECT p.polcmd, p.polpermissive, d.description".into(),
        "    INTO _existing".into(),
        "    FROM pg_policy p".into(),
        "    LEFT JOIN pg_description d ON d.objoid = p.oid AND d.classoid = 'pg_policy'::regclass".into(),
        format!(
            "    WHERE p.polrelid = {} AND p.polname = {escaped_name};",
            regclass(schema, table)
        ),
        "  IF NOT FOUND THEN".into(),
        format!("    {};", policy.sql),
        format!("    COMMENT ON POLICY {qn} ON {qt} IS '{comment}';"),
        format!("  ELSIF _existing.description = '{comment}' THEN"),
        "    NULL; -- unchanged".into(),
        format!(
            "  ELSIF _existing.description IS NULL OR NOT _existing.description LIKE '{MANAGED_PREFIX}%' THEN"
        ),
        format!(
            "    RAISE EXCEPTION 'RLS policy % on table % exists but was not created by gqlize', {escaped_name}, {escaped_table};"
        ),
        format!(
            "  ELSIF _existing.polcmd <> {} OR _existing.polpermissive <> {permissive} THEN",
            PolicyCompiler::escape_literal(cmd)
        ),
        format!("    DROP POLICY {qn} ON {qt};"),
        format!("    {};", policy.sql),
        format!("    COMMENT ON POLICY {qn} ON {qt} IS '{comment}';"),
        "  ELSE".into(),
        format!("    {alter};"),
        format!("    COMMENT ON POLICY {qn} ON {qt} IS '{comment}';"),
        "  END IF;".into(),
        "END $$;".into(),
    ]
    .join("\n")
}

/// The warnings `syncRowSecurity` logs (without `rls.softDeleteFlag`) for a
/// paranoid model whose filter-vocabulary policy mentions `deletedAt`
/// (RFC §6.8): such a policy breaks soft delete under RLS.
pub fn deleted_at_warnings(registry: &Registry, soft_delete_flag: Option<&str>) -> Vec<String> {
    if soft_delete_flag.is_some_and(|f| !f.is_empty()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for m in extract_rls_models(registry) {
        if !m.rls.enabled || !m.model.soft_deletes() || m.def_name.contains('.') {
            continue;
        }
        for (key, decl) in &m.rls.policies {
            for expr in [&decl.using, &decl.with_check].into_iter().flatten() {
                if !truthy(expr) || is_sql_fragment(expr) {
                    continue;
                }
                if mentions_field(expr, "deletedAt") {
                    out.push(format!(
                        "RLS policy '{}_{key}' on paranoid model '{}' mentions the deletedAt column. \
                         This will cause soft-delete operations to fail under RLS. See RFC §6.8 for details.",
                        m.table, m.def_name
                    ));
                }
            }
        }
    }
    out
}

fn mentions_field(v: &Value, field: &str) -> bool {
    match v {
        Value::Object(map) => map.iter().any(|(k, v)| {
            k == field
                || (matches!(v, Value::Object(_) | Value::Array(_)) && mentions_field(v, field))
        }),
        Value::Array(items) => items
            .iter()
            .any(|i| matches!(i, Value::Object(_) | Value::Array(_)) && mentions_field(i, field)),
        _ => false,
    }
}
