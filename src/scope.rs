//! Row-level scope at request time (ormize `scope.ts`, `engine/scope-bridge.ts`,
//! utilize `gate.ts`): resolving `permission.scope` for a model and operation,
//! `__via` markers into relationship quantifiers, merging a scope into a
//! filter, and what a denied write does (`onScopeMiss`).

use std::sync::Arc;

use serde_json::{Map, Value};

use crate::filter::parse_quantifier;
use crate::model::Registry;
use crate::permission::{Context, Permission, Scope, ScopeOperation};
use crate::OrmError;

/// What a write the scope denies outright does (gqlize `onScopeMiss`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScopeMiss {
    /// Report nothing, as a write that matched no row (the default).
    #[default]
    Silent,
    /// Refuse loudly (`ScopeDeniedError`).
    Throw,
}

/// One request's scope inputs.
#[derive(Clone, Default)]
pub struct ScopeCx {
    pub permission: Option<Arc<dyn Permission>>,
    pub context: Context,
    pub on_miss: ScopeMiss,
    /// Some model declares global filters (`options.filters`).
    pub filters: bool,
    /// Global filters lifted for this request (ormize `withoutFilters`).
    pub bypass: std::collections::HashSet<String>,
    /// The request's transaction, when Postgres row-level security applies
    /// (opened with the request's settings and role).
    pub txn: Option<Arc<dyn crate::adapter::Transaction>>,
    /// The request's batched relationship reads ([`crate::read::Batches`]).
    pub batches: Arc<crate::read::Batches>,
    /// The request's transaction holds reads only (an RLS query): its reads
    /// see nothing uncommitted, so the read cache may serve them (ormize's
    /// RLS read wrap).
    pub read_wrap: bool,
    /// [`crate::rls::runtime::RlsConfig::identity`] for the request.
    pub rls_identity: Option<String>,
    /// Cache tags written on the request's transaction, to invalidate again
    /// once it commits (a read outside it may have cached the old rows under
    /// the new generation in between).
    pub after_commit: Arc<std::sync::Mutex<Vec<String>>>,
    /// The queries the request's reads have sent ([`crate::read::Reader::queries`]).
    pub queries: Arc<std::sync::atomic::AtomicUsize>,
    /// When set, what the request's relationship reads waited on, in order:
    /// a batched load by its batch shape ([`crate::read::Batches::load`]),
    /// anything else as `None` (gqlize's incremental delivery tells from it
    /// which deferred work resolves together).
    pub trace: Option<Arc<std::sync::Mutex<Vec<Option<String>>>>>,
    /// Write directly: this request executes a write a
    /// [`crate::plugin::MutationPlugin`] handed off, so the writer must not
    /// hand it off again.
    pub direct: bool,
}

impl ScopeCx {
    /// Record a relationship read in [`Self::trace`], when tracing.
    pub fn traced(&self, event: Option<&str>) {
        if let Some(t) = &self.trace {
            t.lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(event.map(str::to_string));
        }
    }
}

/// `ScopeDeniedError`.
pub fn denied(model: &str, op: ScopeOperation) -> OrmError {
    OrmError::msg(format!(
        "Not permitted: '{}' on '{model}' is out of scope for this principal.",
        op.as_str()
    ))
}

/// `ScopeEscapeError`.
pub fn escape(model: &str, op: ScopeOperation) -> OrmError {
    OrmError::msg(format!(
        "Not permitted: this '{}' would leave a '{model}' row outside the scope this principal may reach.",
        op.as_str()
    ))
}

const LOGICAL: &[&str] = &["and", "or", "not"];

impl ScopeCx {
    pub fn new(permission: Option<Arc<dyn Permission>>, context: Context) -> Self {
        ScopeCx {
            permission,
            context,
            on_miss: ScopeMiss::Silent,
            filters: false,
            bypass: Default::default(),
            txn: None,
            batches: Default::default(),
            read_wrap: false,
            rls_identity: None,
            after_commit: Default::default(),
            queries: Default::default(),
            trace: None,
            direct: false,
        }
    }

    /// Whether any scope can apply (no bag, or a bag without `scope`).
    pub fn active(&self) -> bool {
        self.filters || self.permission.as_ref().is_some_and(|p| p.has_scope())
    }

    /// ormize `resolveGlobalFilters`: the model's filters for `op`, merged
    /// (none for a create).
    pub fn global_filters(
        &self,
        registry: &Registry,
        model: &str,
        op: ScopeOperation,
    ) -> Option<Value> {
        if !self.filters || op == ScopeOperation::Create {
            return None;
        }
        let m = registry.model(model)?;
        let mut merged = None;
        for (name, f) in &m.definition.options.filters {
            if self.bypass.contains(name) {
                continue;
            }
            let applies = f
                .operations
                .as_ref()
                .is_none_or(|ops| ops.iter().any(|o| o == op.as_str()));
            if applies {
                merged = merge_where(merged, Some(&f.where_));
            }
        }
        merged
    }

    /// `resolveRowScope`: the model's scope for `op`, `__via` resolved.
    pub fn resolve(
        &self,
        registry: &Registry,
        model: &str,
        op: ScopeOperation,
    ) -> Result<Scope, OrmError> {
        let Some(p) = &self.permission else {
            return Ok(Scope::Unscoped);
        };
        match p.scope(model, op, &self.context) {
            Scope::Filter {
                where_: Some(w),
                set,
            } => Ok(Scope::Filter {
                where_: Some(resolve_via(registry, model, &w)?),
                set,
            }),
            other => Ok(other),
        }
    }

    /// `scopeMiss`: a denied write is silent unless `onScopeMiss: "throw"`.
    pub fn miss(&self, model: &str, op: ScopeOperation) -> Result<(), OrmError> {
        if op != ScopeOperation::Read && self.on_miss == ScopeMiss::Throw {
            return Err(denied(model, op));
        }
        Ok(())
    }

    /// The scope's filter for `op` (`Ok(None)`: unscoped; `Err(())`: denied).
    pub fn where_for(
        &self,
        registry: &Registry,
        model: &str,
        op: ScopeOperation,
    ) -> Result<Result<Option<Value>, ()>, OrmError> {
        let gf = self.global_filters(registry, model, op);
        Ok(match self.resolve(registry, model, op)? {
            Scope::Deny => Err(()),
            Scope::Unscoped => Ok(gf),
            Scope::Filter { where_, .. } => Ok(merge_where(gf, where_.as_ref())),
        })
    }

    /// `scopedWriteWhere`: `user AND read-scope AND op-scope`, or `None`
    /// (outer) when either scope denies.
    pub fn write_where(
        &self,
        registry: &Registry,
        model: &str,
        op: ScopeOperation,
        user: Option<Value>,
    ) -> Result<Option<Option<Value>>, OrmError> {
        let Ok(own) = self.where_for(registry, model, op)? else {
            return Ok(None);
        };
        let Ok(read) = self.where_for(registry, model, ScopeOperation::Read)? else {
            return Ok(None);
        };
        Ok(Some(merge_where(
            merge_where(user, read.as_ref()),
            own.as_ref(),
        )))
    }
}

fn is_empty_where(w: Option<&Value>) -> bool {
    match w {
        None | Some(Value::Null) => true,
        Some(Value::Object(o)) => o.is_empty(),
        _ => false,
    }
}

/// `normaliseScopeWhere`: logical keys lower-cased.
fn normalise(w: &Value) -> Value {
    match w {
        Value::Array(a) => Value::Array(a.iter().map(normalise).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| {
                    let lower = k.to_lowercase();
                    if LOGICAL.contains(&lower.as_str()) {
                        (lower, normalise(v))
                    } else {
                        (k.clone(), v.clone())
                    }
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `mergeScopeWhere`: `{and: [user, scope]}`, either side optional.
pub fn merge_where(user: Option<Value>, scope: Option<&Value>) -> Option<Value> {
    if is_empty_where(scope) {
        return user;
    }
    let scoped = normalise(scope.expect("non-empty"));
    if is_empty_where(user.as_ref()) {
        return Some(scoped);
    }
    Some(serde_json::json!({ "and": [user.expect("non-empty"), scoped] }))
}

/// `resolveViaMarkers`: `{__via: {path, match}}` → nested `some` / `is`.
pub fn resolve_via(registry: &Registry, model: &str, w: &Value) -> Result<Value, OrmError> {
    let Value::Object(o) = w else {
        return Ok(w.clone());
    };
    let mut out = Map::new();
    for (key, v) in o {
        let lower = key.to_lowercase();
        if LOGICAL.contains(&lower.as_str()) {
            let mapped = match v {
                Value::Array(a) => Value::Array(
                    a.iter()
                        .map(|e| resolve_via(registry, model, e))
                        .collect::<Result<_, _>>()?,
                ),
                other => resolve_via(registry, model, other)?,
            };
            out.insert(lower, mapped);
            continue;
        }
        if key == "__via" {
            if let (Some(Value::Array(path)), Some(m @ Value::Object(_))) =
                (v.get("path"), v.get("match"))
            {
                if !path.is_empty() {
                    let path: Vec<&str> = path.iter().filter_map(Value::as_str).collect();
                    if let Value::Object(resolved) = via_path(registry, &path, m, model)? {
                        out.extend(resolved);
                    }
                    continue;
                }
            }
        }
        if let Some((q, inner)) = parse_quantifier(v) {
            if let Some(a) = registry.model(model).and_then(|m| m.associations.get(key)) {
                let inner = resolve_via(registry, &a.target, &Value::Object(inner.clone()))?;
                out.insert(key.clone(), serde_json::json!({ q: inner }));
                continue;
            }
        }
        out.insert(key.clone(), v.clone());
    }
    Ok(Value::Object(out))
}

fn via_path(registry: &Registry, path: &[&str], m: &Value, model: &str) -> Result<Value, OrmError> {
    let Some((rel, rest)) = path.split_first() else {
        return Ok(m.clone());
    };
    let assoc = registry
        .model(model)
        .and_then(|x| x.associations.get(*rel))
        .ok_or_else(|| {
            OrmError::msg(format!(
                "via path: relationship '{rel}' does not exist on model '{model}'."
            ))
        })?;
    let q = if assoc.kind.is_collection() {
        "some"
    } else {
        "is"
    };
    let inner = via_path(registry, rest, m, &assoc.target)?;
    Ok(serde_json::json!({ *rel: { q: inner } }))
}

/// `excludeRowsFromQuantifiers`: in a create's re-check, a quantifier over
/// the created rows' own model leaves those rows out.
pub fn exclude_rows(
    registry: &Registry,
    w: &Value,
    model: &str,
    excluded_model: &str,
    pk: &str,
    ids: &[Value],
) -> Value {
    let Value::Object(o) = w else {
        return w.clone();
    };
    let mut out = Map::new();
    for (key, v) in o {
        if LOGICAL.contains(&key.to_lowercase().as_str()) {
            let mapped = match v {
                Value::Array(a) => Value::Array(
                    a.iter()
                        .map(|e| exclude_rows(registry, e, model, excluded_model, pk, ids))
                        .collect(),
                ),
                other => exclude_rows(registry, other, model, excluded_model, pk, ids),
            };
            out.insert(key.clone(), mapped);
            continue;
        }
        let assoc = registry.model(model).and_then(|m| m.associations.get(key));
        let (Some((q, inner)), Some(assoc)) = (parse_quantifier(v), assoc) else {
            out.insert(key.clone(), v.clone());
            continue;
        };
        let mut inner = exclude_rows(
            registry,
            &Value::Object(inner.clone()),
            &assoc.target,
            excluded_model,
            pk,
            ids,
        );
        if assoc.target == excluded_model {
            let has_inner = inner.as_object().is_some_and(|o| !o.is_empty());
            if q == "every" {
                if has_inner {
                    inner = serde_json::json!({ "or": [inner, { pk: { "in": ids } }] });
                }
            } else {
                let not_self = serde_json::json!({ pk: { "notIn": ids } });
                inner = if has_inner {
                    serde_json::json!({ "and": [inner, not_self] })
                } else {
                    not_self
                };
            }
        }
        out.insert(key.clone(), serde_json::json!({ q: inner }));
    }
    Value::Object(out)
}
