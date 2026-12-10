//! Reads over the registry through the database adapter: lists (filter, order, page),
//! counts, required-relationship filters, related rows. GraphQL-free: offsets
//! and limits arrive decided (a projection turns cursors into them).

use indexmap::IndexMap;
use sea_query::Condition;
use sea_query::{Alias, Expr, ExprTrait, Func, IntoColumnRef, Query, SimpleExpr};

use crate::adapter::{Backend, ColumnSpec, Stmt};
use serde_json::{Map, Value};

use crate::definition::RelationshipKind;
use crate::entity::{Db, Find};
use crate::filter::{self, FilterCtx};
use crate::model::{Association, Model, Registry};
use crate::OrmError;

/// A row: field name → value.
pub type Row = Map<String, Value>;

/// A relationship that must have a match for a row to be listed (gqlize's
/// `required` includes), with the filter the match must pass.
#[derive(Debug, Clone, Default)]
pub struct Required {
    pub relationship: String,
    pub where_: Option<Value>,
    /// Required relationships of the target, nested.
    pub nested: Vec<Required>,
    /// Soft-deleted target rows (the include's `deleted`).
    pub deleted: Deleted,
}

/// A relationship an eager find JOINs below its rows (a Sequelize
/// `include`), for [`Reader::list_eager`].
#[derive(Debug, Clone, Default)]
pub struct EagerInclude {
    pub rel: String,
    /// An INNER join; else LEFT OUTER.
    pub required: bool,
    pub where_: Option<Value>,
    pub deleted: Deleted,
    pub children: Vec<EagerInclude>,
}

/// One row of an eager find's JOIN: its root row's key, and by include path
/// (`books`, `author->books`) the joined row, if any.
#[derive(Debug, Clone)]
pub struct EagerRow {
    pub root_key: Value,
    pub rows: Vec<(String, Option<Row>)>,
}

/// A relationship a find JOINs (Sequelize `include`), for
/// [`Reader::count_join_rows`].
#[derive(Debug, Clone, Default)]
pub struct JoinCount {
    pub rel: String,
    /// An INNER join (parents without a match drop out); else LEFT.
    pub required: bool,
    pub where_: Option<Value>,
    pub deleted: Deleted,
    /// The target's own joined relationships.
    pub children: Vec<JoinCount>,
}

/// One list read.
#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    /// The client's filter.
    pub where_: Option<Value>,
    /// A filter the read always applies that is not the client's (a row
    /// scope, a global filter): ANDed with `where_`, never refused by
    /// [`Reader::permission`] and not seen by `beforeFind` / `beforeCount`.
    pub scope_where: Option<Value>,
    /// `(field, descending)`, in order. The primary key tiebreaker is added.
    pub order: Vec<(String, bool)>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    /// Keyset paging: only rows after this one in the list's order. The
    /// values of the previous page's last row for every field the order
    /// resolves to (the given order, then the primary key; see
    /// [`Reader::order_fields`] and [`Reader::cursor`]), field-keyed.
    /// Counts ignore it, as they do `limit` and `offset`.
    pub after: Option<Map<String, Value>>,
    pub required: Vec<Required>,
    /// Filters on required relationships that are not the client's (a row
    /// scope on the target), by the relationship's path in `required`
    /// (`assignee`, `assignee.team` for a nested one): ANDed into that
    /// `Required::where_`, and, like `scope_where`, never refused by
    /// [`Reader::permission`]. A path naming no required relationship is an
    /// error.
    pub required_scope: IndexMap<String, Value>,
    /// An extra condition already in column terms (a parent link, a scope).
    pub extra: Option<Condition>,
    /// Soft-deleted rows of a paranoid model.
    pub deleted: Deleted,
    /// Skip the model's `beforeFind` hooks (a JOIN-loaded include, which
    /// Sequelize does not fire them for; or a query they already ran on).
    pub no_before_find: bool,
    /// Skip `beforeCount` / `afterCount` (a window count that rides on a
    /// find, not a count query of its own).
    pub no_count_hooks: bool,
    /// The model's side tables ([`crate::side`]) to read, narrowing what
    /// the reader's permission includes ([`crate::permission::Permission::side`]):
    /// `None` is every included side. A field of a side left out is absent
    /// from the rows, and naming one is refused
    /// ([`crate::SIDE_NOT_INCLUDED`]).
    pub sides: Option<Vec<String>>,
}

/// How a read treats soft-deleted rows (gqlize `GQLTDeletedFilter`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Deleted {
    #[default]
    Exclude,
    Include,
    Only,
}

/// The read side of the model layer.
pub struct Reader<'a> {
    pub registry: &'a Registry,
    pub backend: Backend,
    /// The read cache's `vary` for this caller. With `vary` configured, a
    /// reader without one does not use the cache.
    pub vary: Option<Value>,
    /// Reads on a read-only RLS transaction may use the cache.
    pub read_wrap: bool,
    /// Who reads RLS models (part of their cache keys).
    pub rls_identity: Option<String>,
    /// Counts the queries this reader sends (a request's, to tell work that
    /// reached the database from work that did not).
    pub queries: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    /// The caller's permission: when set, a read whose client filter
    /// ([`ListQuery::where_`], [`Required::where_`]) or order names a field or
    /// relationship it denies is refused
    /// ([`crate::permission::FORBIDDEN_FIELD`]) before it runs. Filters that
    /// are not the client's go in `scope_where` (or `extra`).
    pub permission: Option<std::sync::Arc<dyn crate::permission::Permission>>,
    /// Which side tables ([`crate::side`]) this reader includes, when it has
    /// no [`Self::permission`]: only [`crate::permission::Permission::side`]
    /// is asked (a writer's reads, which include what the request's scope
    /// does without refusing its denied fields).
    pub side_gate: Option<std::sync::Arc<dyn crate::permission::Permission>>,
}

impl<'a> Reader<'a> {
    pub fn new(registry: &'a Registry, backend: Backend) -> Self {
        Reader {
            registry,
            backend,
            vary: None,
            read_wrap: false,
            rls_identity: None,
            queries: None,
            permission: None,
            side_gate: None,
        }
    }

    /// Whether this reader's permission includes side `side` of `m`.
    pub fn side_allowed(&self, m: &Model, side: &str) -> bool {
        crate::permission::Gates(self.permission.as_deref().or(self.side_gate.as_deref()))
            .side(&m.name, side)
    }

    /// The sides of `m` a read includes: those the permission includes,
    /// narrowed by `narrowed` ([`ListQuery::sides`]).
    pub fn included_sides(
        &self,
        m: &Model,
        narrowed: Option<&Vec<String>>,
    ) -> Result<Vec<String>, OrmError> {
        if let Some(n) = narrowed {
            if let Some(unknown) = n.iter().find(|s| !m.sides.contains_key(*s)) {
                return Err(OrmError::msg(format!(
                    "`{}` has no side table `{unknown}`",
                    m.name
                )));
            }
        }
        Ok(m.sides
            .keys()
            .filter(|s| self.side_allowed(m, s))
            .filter(|s| narrowed.is_none_or(|n| n.contains(s)))
            .cloned()
            .collect())
    }

    /// Refuse a read naming a field of a side it does not include
    /// ([`crate::SIDE_NOT_INCLUDED`]): in the client's filter, order and
    /// keyset cursor, and required relationships' filters.
    fn check_sides(&self, m: &Model, q: &ListQuery) -> Result<(), OrmError> {
        if q.sides.is_none() && !self.registry.models.values().any(|x| !x.sides.is_empty()) {
            return Ok(());
        }
        if self.permission.is_none() && self.side_gate.is_some() {
            // a writer's own read: its filters are the write's, with the
            // scope merged in; the writer checked the client's part itself
            // (a scope may name a side the request excludes)
            return Ok(());
        }
        let root = self.included_sides(m, q.sides.as_ref())?;
        let included = |x: &Model, s: &str| {
            if x.name == m.name {
                root.iter().any(|r| r == s)
            } else {
                self.side_allowed(x, s)
            }
        };
        if let Some(w) = &q.where_ {
            crate::side::check_where(self.registry, &included, &m.name, w)?;
        }
        crate::side::check_order(m, &included, &q.order)?;
        for k in q.after.iter().flat_map(|a| a.keys()) {
            crate::side::check_field(m, &included, k)?;
        }
        self.check_required_sides(&included, m, &q.required)
    }

    fn check_required_sides(
        &self,
        included: &dyn crate::side::Included,
        m: &Model,
        required: &[Required],
    ) -> Result<(), OrmError> {
        for r in required {
            let Some(a) = m.associations.get(&r.relationship) else {
                continue;
            };
            if let Some(w) = &r.where_ {
                crate::side::check_where(self.registry, included, &a.target, w)?;
            }
            self.check_required_sides(included, self.model(&a.target)?, &r.nested)?;
        }
        Ok(())
    }

    /// Refuse a read naming a field the reader's permission denies.
    fn check_fields(&self, m: &Model, q: &ListQuery) -> Result<(), OrmError> {
        self.check_sides(m, q)?;
        let Some(p) = &self.permission else {
            return Ok(());
        };
        let gates = crate::permission::Gates(Some(&**p));
        if let Some(w) = &q.where_ {
            crate::permission::check_where(self.registry, gates, &m.name, w)?;
        }
        crate::permission::check_order(self.registry, gates, &m.name, &q.order)?;
        self.check_required(gates, m, &q.required)
    }

    fn check_required(
        &self,
        gates: crate::permission::Gates<'_>,
        m: &Model,
        required: &[Required],
    ) -> Result<(), OrmError> {
        for r in required {
            let Some(a) = m.associations.get(&r.relationship) else {
                continue;
            };
            if !gates.relationship(&m.name, &r.relationship, &a.target) {
                return Err(crate::permission::forbidden_field(
                    &m.name,
                    &r.relationship,
                    "filter",
                ));
            }
            if let Some(w) = &r.where_ {
                crate::permission::check_where(self.registry, gates, &a.target, w)?;
            }
            self.check_required(gates, self.model(&a.target)?, &r.nested)?;
        }
        Ok(())
    }

    /// `required` with each `required_scope` filter ANDed into the
    /// relationship it names (after [`Self::check_fields`], so the scope's
    /// filters are never checked).
    fn scoped_required(&self, q: &ListQuery) -> Result<Vec<Required>, OrmError> {
        fn walk(
            required: &[Required],
            prefix: &str,
            scope: &IndexMap<String, Value>,
            used: &mut usize,
        ) -> Vec<Required> {
            required
                .iter()
                .map(|r| {
                    let path = if prefix.is_empty() {
                        r.relationship.clone()
                    } else {
                        format!("{prefix}.{}", r.relationship)
                    };
                    let mut r = r.clone();
                    if let Some(w) = scope.get(&path) {
                        *used += 1;
                        r.where_ = crate::scope::merge_where(r.where_.take(), Some(w));
                    }
                    r.nested = walk(&r.nested, &path, scope, used);
                    r
                })
                .collect()
        }
        if q.required_scope.is_empty() {
            return Ok(q.required.clone());
        }
        let mut used = 0;
        let out = walk(&q.required, "", &q.required_scope, &mut used);
        if used != q.required_scope.len() {
            let unknown: Vec<&String> = q
                .required_scope
                .keys()
                .filter(|k| {
                    let mut seen = 0;
                    let one: IndexMap<String, Value> =
                        [((*k).clone(), Value::Null)].into_iter().collect();
                    walk(&q.required, "", &one, &mut seen);
                    seen == 0
                })
                .collect();
            return Err(OrmError::msg(format!(
                "`required_scope` names no required relationship: {unknown:?}"
            )));
        }
        Ok(out)
    }

    /// The client's filter and the scope's, together.
    fn full_where(where_: Option<&Value>, scope: Option<&Value>) -> Option<Value> {
        crate::scope::merge_where(where_.cloned(), scope)
    }

    fn sent(&self) {
        if let Some(q) = &self.queries {
            q.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub fn model(&self, name: &str) -> Result<&'a Model, OrmError> {
        self.registry
            .model(name)
            .ok_or_else(|| OrmError::msg(format!("unknown model `{name}`")))
    }

    pub fn entity(
        &self,
        m: &Model,
    ) -> Result<std::sync::Arc<dyn crate::entity::DynEntity>, OrmError> {
        m.entity
            .as_ref()
            .map(|h| h.0.clone())
            .ok_or_else(|| OrmError::msg(format!("model `{}` has no entity", m.name)))
    }

    /// The condition for a list: the client where, the extra condition, and
    /// one `EXISTS` per required relationship.
    pub fn condition(
        &self,
        m: &Model,
        where_: Option<&Value>,
        required: &[Required],
        extra: Option<&Condition>,
    ) -> Result<Condition, OrmError> {
        self.condition_deleted(m, where_, required, extra, Deleted::Exclude)
    }

    pub fn condition_deleted(
        &self,
        m: &Model,
        where_: Option<&Value>,
        required: &[Required],
        extra: Option<&Condition>,
        deleted: Deleted,
    ) -> Result<Condition, OrmError> {
        let cx = FilterCtx::new(self.backend, Some(self.registry));
        self.condition_in(&cx, m, where_, required, extra, deleted)
    }

    /// [`Self::condition_deleted`] in `cx` (a joined read's, whose side
    /// fields read through the sides' joins).
    fn condition_in(
        &self,
        cx: &FilterCtx,
        m: &Model,
        where_: Option<&Value>,
        required: &[Required],
        extra: Option<&Condition>,
        deleted: Deleted,
    ) -> Result<Condition, OrmError> {
        let mut c = Condition::all().add(filter::condition(cx, m, where_)?);
        if m.soft_deletes() {
            if let Some(f) = m.field("deletedAt") {
                let d = Expr::col(Alias::new(&f.column));
                match deleted {
                    Deleted::Exclude => c = c.add(d.is_null()),
                    Deleted::Only => c = c.add(d.is_not_null()),
                    Deleted::Include => {}
                }
            }
        }
        if let Some(e) = extra {
            c = c.add(e.clone());
        }
        for r in required {
            c = c.add(self.exists(m, r)?);
        }
        Ok(c)
    }

    /// `EXISTS (SELECT 1 FROM target WHERE <link> AND <where> AND <nested>)`.
    fn exists(&self, parent: &Model, r: &Required) -> Result<Condition, OrmError> {
        let assoc = parent.associations.get(&r.relationship).ok_or_else(|| {
            OrmError::msg(format!(
                "`{}` has no relationship `{}`",
                parent.name, r.relationship
            ))
        })?;
        let target = self.model(&assoc.target)?;
        let link = link_condition(self.registry, parent, target, assoc)?;
        let inner =
            self.condition_deleted(target, r.where_.as_ref(), &r.nested, None, r.deleted)?;
        let sub = Query::select()
            .expr(Expr::val(1))
            .from(target.table_name())
            .cond_where(link)
            .cond_where(inner)
            .to_owned();
        Ok(Condition::all().add(Expr::exists(sub)))
    }

    /// ORDER BY the requested fields, then the primary key `ASC` unless the
    /// last entry already is the primary key (gqlize's tiebreaker), as
    /// `(column, descending)`.
    pub fn order(
        &self,
        m: &Model,
        order: &[(String, bool)],
    ) -> Result<Vec<(String, bool)>, OrmError> {
        Ok(self
            .order_fields(m, order)?
            .into_iter()
            .map(|(f, desc)| {
                let f = m.field(&f).expect("ordered field");
                let column = match m.side_name(&f.name) {
                    // a side column as a joined read names it
                    Some(s) => format!("{s}.{}", f.column),
                    None => f.column.clone(),
                };
                (column, desc)
            })
            .collect())
    }

    /// [`Self::order`] in field terms: the fields (an exposed method's
    /// `orderBy` expanded) and the primary key tiebreaker, as
    /// `(field, descending)`. A keyset cursor ([`ListQuery::after`]) holds a
    /// value for each.
    pub fn order_fields(
        &self,
        m: &Model,
        order: &[(String, bool)],
    ) -> Result<Vec<(String, bool)>, OrmError> {
        let mut out: Vec<(String, bool)> = Vec::new();
        for (field, desc) in expand_order(m, order) {
            let f = m
                .field(&field)
                .ok_or_else(|| OrmError::msg(format!("`{}` has no field `{field}`", m.name)))?;
            if f.data_type.name.eq_ignore_ascii_case("GEOMETRY") {
                return Err(OrmError::msg(format!(
                    "`{}.{field}` is a geometry column: it cannot be sorted",
                    m.name
                )));
            }
            out.push((f.name.clone(), desc));
        }
        if m.primary_keys.len() > 1 {
            for k in &m.primary_keys {
                if !out.iter().any(|(x, _)| x == k) {
                    out.push((k.clone(), false));
                }
            }
            return Ok(out);
        }
        if out.last().is_none_or(|(f, _)| *f != m.primary_key) {
            out.push((m.primary_key.clone(), false));
        }
        Ok(out)
    }

    /// The keyset cursor of `row` in a list of `model` ordered by `order`:
    /// the row's value for every field of [`Self::order_fields`], for the
    /// next page's [`ListQuery::after`].
    pub fn cursor(
        &self,
        model: &str,
        order: &[(String, bool)],
        row: &Row,
    ) -> Result<Map<String, Value>, OrmError> {
        let m = self.model(model)?;
        self.order_fields(m, order)?
            .into_iter()
            .map(|(f, _)| {
                let v = row
                    .get(&f)
                    .cloned()
                    .ok_or_else(|| OrmError::msg(format!("keyset cursor: the row has no `{f}`")))?;
                Ok((f, v))
            })
            .collect()
    }

    /// [`ListQuery::after`] as a portable `where`: rows after the cursor in
    /// `order` (`a > x OR (a = x AND b > y) OR ...`, `<` for a descending
    /// field). Every ordered field needs a value, and a non-null one (where
    /// a null sorts differs between databases).
    pub fn keyset_where(
        &self,
        m: &Model,
        order: &[(String, bool)],
        after: &Map<String, Value>,
    ) -> Result<Value, OrmError> {
        let fields = self.order_fields(m, order)?;
        let mut values = Vec::with_capacity(fields.len());
        for (f, _) in &fields {
            match after.get(f) {
                None => {
                    return Err(OrmError::msg(format!(
                        "keyset paging on `{}`: `after` has no value for `{f}` (it needs one for every ordered field and the primary key)",
                        m.name
                    )))
                }
                Some(Value::Null) => {
                    return Err(OrmError::msg(format!(
                        "keyset paging on `{}`: `after.{f}` is null; sort by fields that are never null",
                        m.name
                    )))
                }
                Some(v) => values.push(v.clone()),
            }
        }
        if let Some(extra) = after.keys().find(|k| !fields.iter().any(|(f, _)| f == *k)) {
            return Err(OrmError::msg(format!(
                "keyset paging on `{}`: `after.{extra}` is not an ordered field",
                m.name
            )));
        }
        let mut any = Vec::with_capacity(fields.len());
        for i in 0..fields.len() {
            let mut all: Vec<Value> = (0..i)
                .map(|j| serde_json::json!({ fields[j].0.clone(): { "eq": values[j] } }))
                .collect();
            let op = if fields[i].1 { "lt" } else { "gt" };
            all.push(serde_json::json!({ fields[i].0.clone(): { op: values[i] } }));
            any.push(serde_json::json!({ "and": all }));
        }
        Ok(serde_json::json!({ "or": any }))
    }

    /// The list's condition with its keyset cursor ANDed in.
    fn with_keyset(
        &self,
        m: &Model,
        q: &ListQuery,
        condition: Condition,
        joined: &mut Vec<String>,
    ) -> Result<Condition, OrmError> {
        let Some(after) = &q.after else {
            return Ok(condition);
        };
        let w = self.keyset_where(m, &q.order, after)?;
        let cx = self.top_cx(m);
        let c = condition.add(filter::condition(&cx, m, Some(&w))?);
        for s in cx.joined_sides() {
            if !joined.contains(&s) {
                joined.push(s);
            }
        }
        Ok(c)
    }

    /// A context for a top-level read of `m` (its sides joined, when it has
    /// any).
    fn top_cx(&self, m: &Model) -> FilterCtx<'a> {
        if m.sides.is_empty() {
            FilterCtx::new(self.backend, Some(self.registry))
        } else {
            FilterCtx::joined(self.backend, Some(self.registry))
        }
    }

    /// Sequelize `beforeFind` hooks: they see `{where, limit, offset}` and
    /// what they leave is the query.
    pub fn before_find(&self, m: &Model, q: &mut ListQuery) -> Result<(), OrmError> {
        if !m.methods.hooks.contains_key("beforeFind") {
            return Ok(());
        }
        let mut v = serde_json::json!({ "where": q.where_, "limit": q.limit, "offset": q.offset });
        m.run_hooks(&["beforeFind"], &mut v)?;
        q.where_ = v.get("where").cloned().filter(|w| !w.is_null());
        q.limit = v.get("limit").and_then(|l| l.as_u64());
        q.offset = v.get("offset").and_then(|o| o.as_u64());
        Ok(())
    }

    /// Sequelize `afterFind` on a find's rows (an array).
    pub fn after_find(&self, m: &Model, rows: Vec<Row>) -> Result<Vec<Row>, OrmError> {
        if !m.methods.hooks.contains_key("afterFind") {
            return Ok(rows);
        }
        let mut v = Value::Array(rows.into_iter().map(Value::Object).collect());
        m.run_hooks(&["afterFind"], &mut v)?;
        Ok(match v {
            Value::Array(a) => a
                .into_iter()
                .filter_map(|r| r.as_object().cloned())
                .collect(),
            Value::Object(o) => vec![o],
            _ => vec![],
        })
    }

    /// Sequelize `afterFind` on a single-row lookup (the row, or null).
    fn after_find_one(&self, m: &Model, row: Option<Row>) -> Result<Option<Row>, OrmError> {
        if !m.methods.hooks.contains_key("afterFind") {
            return Ok(row);
        }
        let mut v = row.map(Value::Object).unwrap_or(Value::Null);
        m.run_hooks(&["afterFind"], &mut v)?;
        Ok(v.as_object().cloned())
    }

    /// The cache for a read on `db`, its TTL and the shape of the read, when
    /// it may be cached: on the connection (never inside a transaction).
    fn cached(
        &self,
        db: Db<'_>,
        m: &Model,
        operation: &'static str,
        q: &ListQuery,
    ) -> Option<(&'a crate::cache::ReadCache, std::time::Duration, String)> {
        let cache = self.registry.cache.as_deref()?;
        // inside a transaction a read may see writes nobody else can yet,
        // except in a read-only RLS transaction (ormize's read wrap)
        let txn_ok = !db.in_transaction() || self.read_wrap;
        if !txn_ok || (cache.options.vary.is_some() && self.vary.is_none()) {
            return None;
        }
        // reads of RLS models key on who reads them
        let rls = self.rls_identity.as_ref().filter(|_| {
            crate::cache::read_tags(self.registry, &m.name, q)
                .iter()
                .any(|t| {
                    self.registry
                        .model(t)
                        .and_then(|m| m.definition.options.rls.as_ref())
                        .is_some_and(|r| r.enabled)
                })
        });
        // a window count rides on its find: it is admitted as one
        let admitted_as = if operation == "count" && q.no_count_hooks {
            "findAll"
        } else {
            operation
        };
        let ttl = cache.admits(m, admitted_as)?;
        let mut shape = serde_json::json!([
            operation,
            m.name,
            q.where_,
            q.scope_where,
            q.order,
            q.limit,
            q.offset,
            q.after,
            format!("{:?}", q.required),
            q.required_scope,
            format!("{:?}", q.extra),
            format!("{:?}", q.deleted),
            q.no_before_find,
            q.no_count_hooks,
            self.vary,
            rls,
        ]);
        if !m.sides.is_empty() {
            // the sides read are part of the read
            let sides = self.included_sides(m, q.sides.as_ref()).ok()?;
            if let Value::Array(a) = &mut shape {
                a.push(serde_json::json!(sides));
            }
        }
        let shape = shape.to_string();
        Some((cache, ttl, shape))
    }

    /// A find: `beforeFind`, the query, `afterFind` (or the read cache's
    /// answer for it).
    pub async fn list(&self, db: Db<'_>, model: &str, q: &ListQuery) -> Result<Vec<Row>, OrmError> {
        let m = self.model(model)?;
        self.check_fields(m, q)?;
        let Some((cache, ttl, shape)) = self.cached(db, m, "findAll", q) else {
            return self.list_uncached(db, m, q).await;
        };
        let tags = crate::cache::read_tags(self.registry, &m.name, q);
        cache
            .read(
                &shape,
                &tags,
                ttl,
                || self.list_uncached(db, m, q),
                |rows: &Vec<Row>| serde_json::to_string(rows).ok(),
                |text| serde_json::from_str(text).ok(),
            )
            .await
    }

    async fn list_uncached(
        &self,
        db: Db<'_>,
        m: &Model,
        q: &ListQuery,
    ) -> Result<Vec<Row>, OrmError> {
        let mut hooked;
        let q = if q.no_before_find || !m.methods.hooks.contains_key("beforeFind") {
            q
        } else {
            hooked = q.clone();
            self.before_find(m, &mut hooked)?;
            &hooked
        };
        let rows = self.list_raw(db, m, q).await?;
        self.after_find(m, rows)
    }

    async fn list_raw(&self, db: Db<'_>, m: &Model, q: &ListQuery) -> Result<Vec<Row>, OrmError> {
        self.sent();
        let where_ = Self::full_where(q.where_.as_ref(), q.scope_where.as_ref());
        let required = self.scoped_required(q)?;
        let cx = self.top_cx(m);
        let condition = self.condition_in(
            &cx,
            m,
            where_.as_ref(),
            &required,
            q.extra.as_ref(),
            q.deleted,
        )?;
        let mut joins = cx.joined_sides();
        let condition = self.with_keyset(m, q, condition, &mut joins)?;
        let sides = if m.sides.is_empty() {
            None
        } else {
            Some(self.included_sides(m, q.sides.as_ref())?)
        };
        let find = Find {
            condition,
            order: self.order(m, &q.order)?,
            limit: q.limit,
            offset: q.offset,
            sides,
            joins,
        };
        let rows = self.entity(m)?.find(db, find).await?;
        Ok(rows
            .into_iter()
            .map(|r| to_fields(m, r, self.backend))
            .collect())
    }

    /// A count: `beforeCount` (it sees `{where}`), the query, `afterCount`
    /// (or the read cache's answer for it).
    pub async fn count(&self, db: Db<'_>, model: &str, q: &ListQuery) -> Result<u64, OrmError> {
        let m = self.model(model)?;
        self.check_fields(m, q)?;
        let Some((cache, ttl, shape)) = self.cached(db, m, "count", q) else {
            return self.count_uncached(db, m, q).await;
        };
        let tags = crate::cache::read_tags(self.registry, &m.name, q);
        cache
            .read(
                &shape,
                &tags,
                ttl,
                || self.count_uncached(db, m, q),
                |n: &u64| Some(n.to_string()),
                |text| text.parse().ok(),
            )
            .await
    }

    async fn count_uncached(&self, db: Db<'_>, m: &Model, q: &ListQuery) -> Result<u64, OrmError> {
        self.sent();
        let hooks = !q.no_count_hooks
            && (m.methods.hooks.contains_key("beforeCount")
                || m.methods.hooks.contains_key("afterCount"));
        let mut where_ = q.where_.clone();
        if hooks && m.methods.hooks.contains_key("beforeCount") {
            let mut v = serde_json::json!({ "where": where_ });
            m.run_hooks(&["beforeCount"], &mut v)?;
            where_ = v.get("where").cloned().filter(|w| !w.is_null());
        }
        let where_ = Self::full_where(where_.as_ref(), q.scope_where.as_ref());
        let required = self.scoped_required(q)?;
        let cx = self.top_cx(m);
        let condition = self.condition_in(
            &cx,
            m,
            where_.as_ref(),
            &required,
            q.extra.as_ref(),
            q.deleted,
        )?;
        let joined = cx.joined_sides();
        let n = if joined.is_empty() {
            self.entity(m)?.count(db, condition).await?
        } else {
            // only the sides the condition names are joined
            self.entity(m)?.count_sides(db, condition, joined).await?
        };
        if hooks && m.methods.hooks.contains_key("afterCount") {
            let mut v = Value::from(n);
            m.run_hooks(&["afterCount"], &mut v)?;
            return Ok(v.as_u64().unwrap_or(n));
        }
        Ok(n)
    }

    /// Sequelize's `count` over a find's JOINed includes: one per join row
    /// (no `DISTINCT`), so a parent with three related rows counts three, a
    /// LEFT-joined parent with none counts one and an INNER-joined one zero.
    /// Hooks as in [`Reader::count`]. Without joins it is that count.
    pub async fn count_join_rows(
        &self,
        db: Db<'_>,
        model: &str,
        q: &ListQuery,
        joins: &[JoinCount],
    ) -> Result<u64, OrmError> {
        if joins.is_empty() {
            return self.count(db, model, q).await;
        }
        let m = self.model(model)?;
        self.check_fields(m, q)?;
        let hooks = !q.no_count_hooks;
        let mut where_ = q.where_.clone();
        if hooks && m.methods.hooks.contains_key("beforeCount") {
            let mut v = serde_json::json!({ "where": where_ });
            m.run_hooks(&["beforeCount"], &mut v)?;
            where_ = v.get("where").cloned().filter(|w| !w.is_null());
        }
        let where_ = Self::full_where(where_.as_ref(), q.scope_where.as_ref());
        let required = self.scoped_required(q)?;
        let cx = self.top_cx(m);
        let condition = self.condition_in(
            &cx,
            m,
            where_.as_ref(),
            &required,
            q.extra.as_ref(),
            q.deleted,
        )?;
        for j in joins {
            self.check_join_sides(m, j)?;
        }
        let rows = self.join_rows(m, joins)?;
        let total: SimpleExpr = Func::coalesce([
            SimpleExpr::from(Func::sum(rows)),
            SimpleExpr::from(Expr::val(0)),
        ])
        .into();
        let total = match self.backend {
            Backend::Postgres => total.cast_as(Alias::new("BIGINT")),
            Backend::MySql => total.cast_as(Alias::new("SIGNED")),
            _ => total,
        };
        let mut select = Query::select();
        select.expr_as(total, Alias::new("n")).from(m.table_name());
        self.join_sides(&mut select, m, &cx.joined_sides())?;
        select.cond_where(condition);
        self.sent();
        let n = crate::adapter::query_u64(db, self.backend.build(&select)).await?;
        if hooks && m.methods.hooks.contains_key("afterCount") {
            let mut v = Value::from(n);
            m.run_hooks(&["afterCount"], &mut v)?;
            return Ok(v.as_u64().unwrap_or(n));
        }
        Ok(n)
    }

    /// The join rows one row of `parent` (the enclosing query's table) makes
    /// with `joins`: the product, over each join, of its matching rows' own
    /// join rows (at least one for a LEFT join).
    fn join_rows(&self, parent: &Model, joins: &[JoinCount]) -> Result<SimpleExpr, OrmError> {
        let mut product: SimpleExpr = Expr::val(1);
        for j in joins {
            let assoc = parent.associations.get(&j.rel).ok_or_else(|| {
                OrmError::msg(format!("`{}` has no relationship `{}`", parent.name, j.rel))
            })?;
            let target = self.model(&assoc.target)?;
            let column = |m: &Model, field: &str| {
                m.field(field)
                    .map(|f| f.column.clone())
                    .ok_or_else(|| OrmError::msg(format!("`{}` has no field `{field}`", m.name)))
            };
            let link: SimpleExpr = if assoc.is_btm() {
                let (_, fk, other) = assoc.join_columns(self.registry).ok_or_else(|| {
                    OrmError::msg(format!("`{}.{}` has no join table", parent.name, j.rel))
                })?;
                let table = assoc.join_table_name(self.registry).ok_or_else(|| {
                    OrmError::msg(format!("`{}.{}` has no join table", parent.name, j.rel))
                })?;
                let tk = assoc.target_key.as_deref().unwrap_or(&target.primary_key);
                let sub = Query::select()
                    .column(Alias::new(&other))
                    .from(table.clone())
                    .and_where(
                        Expr::col(crate::table::column_of(table, &fk))
                            .equals(parent.column_name(&column(parent, &assoc.source_key)?)),
                    )
                    .to_owned();
                Expr::col(target.column_name(&column(target, tk)?)).in_subquery(sub)
            } else {
                let (tfield, pfield) = match assoc.kind {
                    RelationshipKind::BelongsTo => (&assoc.source_key, &assoc.foreign_key),
                    _ => (&assoc.foreign_key, &assoc.source_key),
                };
                Expr::col(target.column_name(&column(target, tfield)?))
                    .equals(parent.column_name(&column(parent, pfield)?))
            };
            let condition =
                self.condition_deleted(target, j.where_.as_ref(), &[], None, j.deleted)?;
            let inner = self.join_rows(target, &j.children)?;
            let sub = Query::select()
                .expr(Func::coalesce([
                    SimpleExpr::from(Func::sum(inner)),
                    SimpleExpr::from(Expr::val(0)),
                ]))
                .from(target.table_name())
                .cond_where(condition.add(link))
                .to_owned();
            let matched = SimpleExpr::SubQuery(
                None,
                Box::new(sea_query::SubQueryStatement::SelectStatement(sub)),
            );
            let factor = if j.required {
                matched
            } else {
                Expr::case(matched.clone().gt(0), matched)
                    .finally(Expr::val(1))
                    .into()
            };
            product = product.mul(factor);
        }
        Ok(product)
    }

    /// LEFT JOIN `m`'s sides `names` under their names onto a statement
    /// reading `m`'s table unaliased.
    fn join_sides(
        &self,
        select: &mut sea_query::SelectStatement,
        m: &Model,
        names: &[String],
    ) -> Result<(), OrmError> {
        for n in names {
            let side = m
                .sides
                .get(n)
                .ok_or_else(|| OrmError::msg(format!("`{}` has no side table `{n}`", m.name)))?;
            side.join()
                .join(select, n, Expr::col(m.column_name(&side.owner_key)));
        }
        Ok(())
    }

    /// Refuse a counted join's filter naming a side its target excludes.
    fn check_join_sides(&self, parent: &Model, j: &JoinCount) -> Result<(), OrmError> {
        let Some(a) = parent.associations.get(&j.rel) else {
            return Ok(());
        };
        let target = self.model(&a.target)?;
        if let Some(w) = &j.where_ {
            let included = |x: &Model, s: &str| self.side_allowed(x, s);
            crate::side::check_where(self.registry, &included, &target.name, w)?;
        }
        for c in &j.children {
            self.check_join_sides(target, c)?;
        }
        Ok(())
    }

    /// Refuse an eager include's filter naming a side its target excludes.
    fn check_include_sides(&self, parent: &Model, inc: &EagerInclude) -> Result<(), OrmError> {
        let Some(a) = parent.associations.get(&inc.rel) else {
            return Ok(());
        };
        let target = self.model(&a.target)?;
        if let Some(w) = &inc.where_ {
            let included = |x: &Model, s: &str| self.side_allowed(x, s);
            crate::side::check_where(self.registry, &included, &target.name, w)?;
        }
        for c in &inc.children {
            self.check_include_sides(target, c)?;
        }
        Ok(())
    }

    /// The sides of an include's target an eager find reads.
    fn include_sides(&self, m: &Model) -> Vec<String> {
        m.sides
            .keys()
            .filter(|s| self.side_allowed(m, s))
            .cloned()
            .collect()
    }

    /// Sequelize's eager find, as gqlize issues it: the root rows (the
    /// query `q`, narrowed to `attributes`, with the window count) as a
    /// subquery, every include LEFT (or INNER) JOINed with all its columns
    /// and its `where` in the `ON`, ordered by the root's order. The rows come
    /// back in the database's own order, which is what orders a JOINed
    /// collection (gqlize hoists no order for it). `belongsToMany` includes
    /// are not JOINed here.
    pub async fn list_eager(
        &self,
        db: Db<'_>,
        root: &str,
        q: &ListQuery,
        attributes: &[String],
        includes: &[EagerInclude],
    ) -> Result<Vec<EagerRow>, OrmError> {
        let rm = self.model(root)?;
        self.check_fields(rm, q)?;
        for inc in includes {
            self.check_include_sides(rm, inc)?;
        }
        let ralias = Alias::new(&rm.name);
        let where_ = Self::full_where(q.where_.as_ref(), q.scope_where.as_ref());
        let required = self.scoped_required(q)?;
        let cx = self.top_cx(rm);
        let condition = self.condition_in(
            &cx,
            rm,
            where_.as_ref(),
            &required,
            q.extra.as_ref(),
            q.deleted,
        )?;
        let mut joined = cx.joined_sides();
        let condition = self.with_keyset(rm, q, condition, &mut joined)?;
        let order = self.order(rm, &q.order)?;
        let mut sub = Query::select();
        // the side columns (`<side>.<column>`) the root subquery selects
        let mut side_cols: Vec<String> = Vec::new();
        let root_sides = if rm.sides.is_empty() {
            Vec::new()
        } else {
            self.included_sides(rm, q.sides.as_ref())?
        };
        for a in attributes {
            let f = rm
                .field(a)
                .ok_or_else(|| OrmError::msg(format!("`{}` has no field `{a}`", rm.name)))?;
            match rm.side_name(&f.name) {
                None => {
                    sub.column(Alias::new(&f.column));
                }
                Some(s) => {
                    if !root_sides.iter().any(|r| r == s) {
                        continue;
                    }
                    let c = format!("{s}.{}", f.column);
                    if !side_cols.contains(&c) {
                        sub.expr_as(Expr::col((Alias::new(s), Alias::new(&c))), Alias::new(&c));
                        side_cols.push(c);
                    }
                    if !joined.iter().any(|j| j == s) {
                        joined.push(s.to_string());
                    }
                }
            }
        }
        for (c, _) in &order {
            let side = rm.fields.values().find_map(|f| {
                rm.side_name(&f.name)
                    .filter(|s| *c == format!("{s}.{}", f.column))
                    .map(str::to_string)
            });
            if let Some(s) = side {
                if !side_cols.contains(c) {
                    sub.expr_as(Expr::col((Alias::new(&s), Alias::new(c))), Alias::new(c));
                    side_cols.push(c.clone());
                }
                if !joined.contains(&s) {
                    joined.push(s);
                }
            }
        }
        match self.backend {
            Backend::Sqlite => {
                sub.expr_as(Expr::cust("COUNT(1) OVER()"), Alias::new("full_count"));
            }
            Backend::Postgres => {
                sub.expr_as(Expr::cust("COUNT(*) OVER()"), Alias::new("full_count"));
            }
            _ => {}
        }
        sub.from(rm.table_name());
        self.join_sides(&mut sub, rm, &joined)?;
        if !condition.is_empty() {
            sub.cond_where(condition);
        }
        for (c, desc) in &order {
            let by: sea_query::ColumnRef = if side_cols.contains(c) {
                let s = c.split_once('.').map(|(s, _)| s).unwrap_or(c);
                (Alias::new(s), Alias::new(c)).into_column_ref()
            } else {
                Alias::new(c).into_column_ref()
            };
            sub.order_by(
                by,
                if *desc {
                    sea_query::Order::Desc
                } else {
                    sea_query::Order::Asc
                },
            );
        }
        if let Some(l) = q.limit {
            sub.limit(l);
        }
        if let Some(o) = q.offset.filter(|o| *o > 0) {
            sub.offset(o);
        }
        let mut outer = Query::select();
        outer.column((ralias.clone(), sea_query::Asterisk));
        outer.from_subquery(sub, ralias.clone());
        let mut paths: Vec<(String, &Model)> = Vec::new();
        self.eager_joins(&mut outer, rm, &rm.name, "", includes, &mut paths)?;
        for (c, desc) in &order {
            outer.order_by(
                (ralias.clone(), Alias::new(c)),
                if *desc {
                    sea_query::Order::Desc
                } else {
                    sea_query::Order::Asc
                },
            );
        }
        // values inlined (escaped), as Sequelize sends them: a bound
        // parameter can change the plan, and the plan is the order
        let sql = match self.backend {
            Backend::Postgres => outer.to_string(sea_query::PostgresQueryBuilder),
            Backend::MySql => outer.to_string(sea_query::MysqlQueryBuilder),
            Backend::Sqlite => outer.to_string(sea_query::SqliteQueryBuilder),
        };
        // the result's columns: the root's (by column name), then every
        // include's as `{path}.{column}`, typed as their entity types them
        let root_cols = self.entity(rm)?.columns();
        let pk_col = rm
            .field(&rm.primary_key)
            .map(|f| f.column.clone())
            .unwrap_or_default();
        let pk_spec = root_cols
            .iter()
            .find(|c| c.name == pk_col)
            .cloned()
            .ok_or_else(|| OrmError::msg(format!("`{}` has no key column", rm.name)))?;
        let mut specs = vec![pk_spec];
        let mut spans = Vec::with_capacity(paths.len());
        for (path, m) in &paths {
            let mut cols = self.entity(m)?.columns();
            for s in self.include_sides(m) {
                cols.extend(m.sides[&s].join().specs());
            }
            let prefix = format!("{}.", path.replace("->", "."));
            let start = specs.len();
            let pk = m.field(&m.primary_key).map(|f| f.column.clone());
            let pk_at = cols
                .iter()
                .position(|c| Some(&c.name) == pk.as_ref())
                .map(|i| start + i);
            specs.extend(
                cols.iter()
                    .map(|c| ColumnSpec::new(format!("{prefix}{}", c.name), c.ty.clone())),
            );
            spans.push((start, cols, pk_at));
        }
        self.sent();
        let results = db.query(Stmt::raw(sql), &specs).await?;
        let mut out = Vec::with_capacity(results.len());
        for mut r in results {
            // the key as its column holds it (INTEGER is 32-bit on Postgres
            // and MySQL)
            let root_key = crate::convert::from_db_value(std::mem::replace(
                &mut r[0],
                sea_query::Value::String(None),
            ));
            let mut rows = Vec::with_capacity(paths.len());
            for ((path, m), (start, cols, pk_at)) in paths.iter().zip(&spans) {
                // a LEFT JOIN miss: the primary key is NULL
                let miss = pk_at.is_some_and(|i| crate::adapter::is_null(&r[i]));
                let row = if miss {
                    None
                } else {
                    let raw: Map<String, Value> = cols
                        .iter()
                        .enumerate()
                        .map(|(i, c)| {
                            let v = std::mem::replace(
                                &mut r[start + i],
                                sea_query::Value::String(None),
                            );
                            (c.name.clone(), crate::convert::from_db_value(v))
                        })
                        .collect();
                    Some(to_fields(m, raw, self.backend))
                };
                rows.push((path.clone(), row));
            }
            out.push(EagerRow { root_key, rows });
        }
        Ok(out)
    }

    /// The JOINs of an eager find (Sequelize's `include`), depth first, and
    /// each include's path (`author->books`) with its model.
    fn eager_joins<'m>(
        &'m self,
        select: &mut sea_query::SelectStatement,
        parent: &'m Model,
        parent_alias: &str,
        prefix: &str,
        includes: &[EagerInclude],
        paths: &mut Vec<(String, &'m Model)>,
    ) -> Result<(), OrmError> {
        for inc in includes {
            let assoc = parent.associations.get(&inc.rel).ok_or_else(|| {
                OrmError::msg(format!(
                    "`{}` has no relationship `{}`",
                    parent.name, inc.rel
                ))
            })?;
            if assoc.is_btm() {
                continue;
            }
            let target = self.model(&assoc.target)?;
            let path = if prefix.is_empty() {
                inc.rel.clone()
            } else {
                format!("{prefix}->{}", inc.rel)
            };
            let column = |m: &Model, field: &str| -> Result<String, OrmError> {
                m.field(field)
                    .map(|f| f.column.clone())
                    .ok_or_else(|| OrmError::msg(format!("`{}` has no field `{field}`", m.name)))
            };
            let (pfield, tfield) = match assoc.kind {
                RelationshipKind::BelongsTo => (&assoc.foreign_key, &assoc.source_key),
                _ => (&assoc.source_key, &assoc.foreign_key),
            };
            let mut on = Condition::all().add(
                Expr::col((
                    Alias::new(parent_alias),
                    Alias::new(column(parent, pfield)?),
                ))
                .equals((Alias::new(&path), Alias::new(column(target, tfield)?))),
            );
            let mut cx = crate::filter::FilterCtx::new(self.backend, Some(self.registry));
            cx.qualifier = Some(path.clone());
            let filter = crate::filter::condition(&cx, target, inc.where_.as_ref())?;
            if !filter.is_empty() {
                on = on.add(filter);
            }
            if target.soft_deletes() {
                if let Some(f) = target.field("deletedAt") {
                    let d = Expr::col((Alias::new(&path), Alias::new(&f.column)));
                    match inc.deleted {
                        Deleted::Exclude => on = on.add(d.is_null()),
                        Deleted::Only => on = on.add(d.is_not_null()),
                        Deleted::Include => {}
                    }
                }
            }
            let join = if inc.required {
                sea_query::JoinType::InnerJoin
            } else {
                sea_query::JoinType::LeftJoin
            };
            select.join_as(join, target.table_name(), Alias::new(&path), on);
            let dotted = path.replace("->", ".");
            // the target's sides, under `<path>.<side>`
            for s in self.include_sides(target) {
                let side = target.sides[&s].join();
                let alias = format!("{path}.{s}");
                side.join(
                    select,
                    &alias,
                    Expr::col((Alias::new(&path), Alias::new(&side.owner_key))),
                );
                for spec in side.specs() {
                    select.expr_as(
                        Expr::col((Alias::new(&alias), Alias::new(&spec.name))),
                        Alias::new(format!("{dotted}.{}", spec.name)),
                    );
                }
            }
            for f in target
                .fields
                .values()
                .filter(|f| target.side_name(&f.name).is_none())
            {
                let c = Expr::col((Alias::new(&path), Alias::new(&f.column)));
                // a geometry column as its GeoJSON (decoded as `columns()`
                // types it: JSON)
                let e = match crate::geometry::Geometry::from_data_type(&f.data_type) {
                    Some(Ok(g)) => g.select(c),
                    _ => c,
                };
                select.expr_as(e, Alias::new(format!("{dotted}.{}", f.column)));
            }
            paths.push((path.clone(), target));
            self.eager_joins(select, target, &path, &path, &inc.children, paths)?;
        }
        Ok(())
    }

    /// The condition linking `parent`'s relationship `rel` to one parent row:
    /// for a collection or `hasOne`, `target.fk = <parent key>`; for
    /// `belongsTo`, `target.key = <parent fk>`. `None` when the parent's key is
    /// null (nothing can match).
    pub fn related_condition(
        &self,
        parent: &Model,
        rel: &str,
        parent_row: &Row,
    ) -> Result<Option<Condition>, OrmError> {
        let assoc = parent.associations.get(rel).ok_or_else(|| {
            OrmError::msg(format!("`{}` has no relationship `{rel}`", parent.name))
        })?;
        let target = self.model(&assoc.target)?;
        if assoc.is_btm() {
            // target.key IN (SELECT other FROM join WHERE fk = <parent key>)
            let value = parent_row
                .get(&assoc.source_key)
                .cloned()
                .unwrap_or(Value::Null);
            if matches!(value, Value::Null) {
                return Ok(None);
            }
            let (_, fk, other) = assoc.join_columns(self.registry).ok_or_else(|| {
                OrmError::msg(format!("`{}.{rel}` has no join table", parent.name))
            })?;
            let table = assoc.join_table_name(self.registry).ok_or_else(|| {
                OrmError::msg(format!("`{}.{rel}` has no join table", parent.name))
            })?;
            let tk = assoc.target_key.as_deref().unwrap_or(&target.primary_key);
            let tcol = &target
                .field(tk)
                .ok_or_else(|| OrmError::msg("bad target key"))?
                .column;
            let sub = Query::select()
                .column(Alias::new(&other))
                .from(table)
                .and_where(Expr::col(Alias::new(&fk)).eq(value_expr(&value)))
                .to_owned();
            return Ok(Some(
                Condition::all().add(Expr::col(target.column_name(tcol)).in_subquery(sub)),
            ));
        }
        let (target_col, parent_field) = match assoc.kind {
            RelationshipKind::BelongsTo => (
                &target.field(&assoc.source_key).expect("key").column,
                &assoc.foreign_key,
            ),
            _ => (
                &target.field(&assoc.foreign_key).expect("fk").column,
                &assoc.source_key,
            ),
        };
        let value = parent_row.get(parent_field).cloned().unwrap_or(Value::Null);
        if matches!(value, Value::Null) {
            return Ok(None);
        }
        let v = match &value {
            Value::Number(n) => n
                .as_i64()
                .map(Expr::val)
                .unwrap_or_else(|| Expr::val(n.to_string())),
            Value::String(s) => Expr::val(s.clone()),
            other => Expr::val(other.to_string()),
        };
        Ok(Some(
            Condition::all().add(Expr::col(Alias::new(target_col)).eq(v)),
        ))
    }

    /// How to load a relationship for many parents in one query: the
    /// parent's field holding the link value and the target's field it
    /// matches. `None` for `belongsToMany` (linked through a join table).
    pub fn batch_link(&self, parent: &Model, rel: &str) -> Option<BatchLink> {
        let assoc = parent.associations.get(rel)?;
        if assoc.is_btm() {
            return None;
        }
        let target = self.model(&assoc.target).ok()?;
        let (target_field, parent_field) = match assoc.kind {
            RelationshipKind::BelongsTo => (&assoc.source_key, &assoc.foreign_key),
            _ => (&assoc.foreign_key, &assoc.source_key),
        };
        Some(BatchLink {
            target_column: target.field(target_field)?.column.clone(),
            target_field: target_field.clone(),
            parent_field: parent_field.clone(),
        })
    }

    /// Find one row by primary key value (soft-deleted rows per `deleted`).
    pub async fn by_pk(
        &self,
        db: Db<'_>,
        model: &str,
        key: &Value,
    ) -> Result<Option<Row>, OrmError> {
        self.by_pk_deleted(db, model, key, Deleted::Include).await
    }

    pub async fn by_pk_deleted(
        &self,
        db: Db<'_>,
        model: &str,
        key: &Value,
        deleted: Deleted,
    ) -> Result<Option<Row>, OrmError> {
        let m = self.model(model)?;
        let pk_meta = m.field(&m.primary_key).expect("pk");
        let pk = &pk_meta.column;
        // a key from a global id is a string; an integer column wants a number
        let key = &match key {
            Value::String(s)
                if matches!(
                    pk_meta.data_type.name.as_str(),
                    "INTEGER" | "BIGINT" | "SMALLINT"
                ) && s.parse::<i64>().is_ok() =>
            {
                Value::from(s.parse::<i64>().expect("checked"))
            }
            other => other.clone(),
        };
        let v = match key {
            Value::Number(n) => n
                .as_i64()
                .map(Expr::val)
                .unwrap_or_else(|| Expr::val(n.to_string())),
            Value::String(s) => Expr::val(s.clone()),
            other => Expr::val(other.to_string()),
        };
        let extra = Condition::all().add(Expr::col(Alias::new(pk)).eq(v));
        // Sequelize `findByPk`: `beforeFind` may narrow it, `afterFind` sees
        // the row (or null)
        let mut q = ListQuery {
            extra: Some(extra),
            limit: Some(1),
            deleted,
            ..Default::default()
        };
        self.before_find(m, &mut q)?;
        let row = self.list_raw(db, m, &q).await?.into_iter().next();
        self.after_find_one(m, row)
    }
}

/// utilize `expandOrderBy`: an exposed method's `orderBy` stands for the
/// columns it names (or what its function returns), in the same direction.
pub fn expand_order(m: &Model, order: &[(String, bool)]) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for (field, desc) in order {
        if m.field(field).is_none() {
            if let Some(f) = m.methods.order_by.get(field) {
                out.extend(f(*desc));
                continue;
            }
            let declared = m
                .definition
                .expose
                .instance_methods
                .query
                .get(field)
                .and_then(|d| d.order_by.as_ref());
            if let Some(Value::Array(cols)) = declared {
                out.extend(
                    cols.iter()
                        .filter_map(|c| c.as_str())
                        .map(|c| (c.to_string(), *desc)),
                );
                continue;
            }
        }
        out.push((field.clone(), *desc));
    }
    out
}

/// `target.<col> = parent.<col>` for a correlated subquery.
fn link_condition(
    registry: &Registry,
    parent: &Model,
    target: &Model,
    assoc: &Association,
) -> Result<Condition, OrmError> {
    if assoc.is_btm() {
        let (_, fk, other) = assoc
            .join_columns(registry)
            .ok_or_else(|| OrmError::msg("no join table"))?;
        let table = assoc
            .join_table_name(registry)
            .ok_or_else(|| OrmError::msg("no join table"))?;
        let tk = assoc.target_key.as_deref().unwrap_or(&target.primary_key);
        let tcol = &target
            .field(tk)
            .ok_or_else(|| OrmError::msg("bad target key"))?
            .column;
        let pcol = &parent
            .field(&assoc.source_key)
            .ok_or_else(|| OrmError::msg("bad key"))?
            .column;
        let sub = Query::select()
            .column((Alias::new("_j"), Alias::new(&other)))
            .from_as(table, Alias::new("_j"))
            .and_where(
                Expr::col((Alias::new("_j"), Alias::new(&fk))).equals(parent.column_name(pcol)),
            )
            .to_owned();
        return Ok(Condition::all().add(Expr::col(target.column_name(tcol)).in_subquery(sub)));
    }
    let (t_col, p_col) = match assoc.kind {
        RelationshipKind::BelongsTo => (
            &target
                .field(&assoc.source_key)
                .ok_or_else(|| OrmError::msg("bad key"))?
                .column,
            &parent
                .field(&assoc.foreign_key)
                .ok_or_else(|| OrmError::msg("bad fk"))?
                .column,
        ),
        _ => (
            &target
                .field(&assoc.foreign_key)
                .ok_or_else(|| OrmError::msg("bad fk"))?
                .column,
            &parent
                .field(&assoc.source_key)
                .ok_or_else(|| OrmError::msg("bad key"))?
                .column,
        ),
    };
    Ok(
        Condition::all()
            .add(Expr::col(target.column_name(t_col)).equals(parent.column_name(p_col))),
    )
}

fn value_expr(value: &Value) -> sea_query::SimpleExpr {
    match value {
        Value::Number(n) => n
            .as_i64()
            .map(Expr::val)
            .unwrap_or_else(|| Expr::val(n.to_string())),
        Value::String(s) => Expr::val(s.clone()),
        other => Expr::val(other.to_string()),
    }
}

/// A column-keyed row → a field-keyed row.
/// A column-keyed row read from the database → a field-keyed row, each
/// value typed as `backend`'s JS driver returns it
/// ([`crate::convert::driver_value`]).
pub fn to_fields(m: &Model, mut row: Map<String, Value>, backend: Backend) -> Row {
    let mut out = Row::new();
    for f in m.fields.values() {
        let v = match m.side_name(&f.name) {
            None => row.remove(&f.column).unwrap_or(Value::Null),
            // a side the read did not include: absent, not null
            Some(s) => match row.remove(&format!("{s}.{}", f.column)) {
                Some(v) => v,
                None => continue,
            },
        };
        out.insert(
            f.name.clone(),
            crate::convert::driver_value(backend, &f.data_type.name, v),
        );
    }
    out
}

/// A field-keyed row → a column-keyed row of the model's own table (for
/// writes; side table fields are left out, [`crate::side`] writes them).
pub fn to_columns(m: &Model, row: &Row) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in row {
        if let Some(f) = m.field(k).filter(|f| m.side_name(&f.name).is_none()) {
            out.insert(f.column.clone(), v.clone());
        }
    }
    out
}

/// A relationship loaded for many parents at once (see
/// [`Reader::batch_link`]): `target.target_column IN (parent values)`, the
/// rows then grouped by [`BatchLink::key`] of `target_field`.
#[derive(Debug, Clone)]
pub struct BatchLink {
    pub target_column: String,
    pub target_field: String,
    pub parent_field: String,
}

impl BatchLink {
    /// `target_column IN (values)`.
    pub fn condition(&self, values: &[Value]) -> Condition {
        let vals: Vec<sea_query::SimpleExpr> = values
            .iter()
            .map(|v| match v {
                Value::Number(n) => n
                    .as_i64()
                    .map(Expr::val)
                    .unwrap_or_else(|| Expr::val(n.to_string())),
                Value::String(s) => Expr::val(s.clone()),
                other => Expr::val(other.to_string()),
            })
            .collect();
        Condition::all().add(Expr::col(Alias::new(&self.target_column)).is_in(vals))
    }

    /// A link value as a grouping key (`1` and `"1"` are the same link).
    pub fn key(v: &Value) -> Option<String> {
        match v {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        }
    }
}

/// Per-request batching of relationship reads (a DataLoader): sibling loads
/// of the same relationship with the same query (`shape`) join one batch,
/// whose first member waits until no new member arrives, then runs one
/// `IN (...)` query for every member's link value and hands each its rows.
#[derive(Default)]
pub struct Batches {
    pending: std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<Batch>>>,
}

#[derive(Default)]
struct Batch {
    /// Link values (deduplicated by key), and whether the batch has closed.
    members: std::sync::Mutex<(Vec<Value>, std::collections::HashSet<String>, bool)>,
    result: tokio::sync::OnceCell<Result<std::collections::HashMap<String, Vec<Row>>, OrmError>>,
}

impl Batches {
    /// The rows of batch `shape` whose `link.target_field` matches `value`.
    /// `load` runs the batch's query for every member's value (whichever
    /// member runs it, the query is the same).
    pub async fn load<F, Fut>(
        &self,
        shape: &str,
        link: &BatchLink,
        value: &Value,
        load: F,
    ) -> Result<Vec<Row>, OrmError>
    where
        F: FnOnce(Vec<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<Vec<Row>, OrmError>>,
    {
        let Some(key) = BatchLink::key(value) else {
            return Ok(vec![]);
        };
        let batch = loop {
            let batch = self
                .pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(shape.to_string())
                .or_default()
                .clone();
            let mut m = batch.members.lock().unwrap_or_else(|p| p.into_inner());
            if m.2 {
                // closed between the lookup and here: open a new one
                drop(m);
                self.close(shape, &batch);
                continue;
            }
            if m.1.insert(key.clone()) {
                m.0.push(value.clone());
            }
            drop(m);
            break batch;
        };
        let groups = batch
            .result
            .get_or_init(|| async {
                // let siblings join: yield until a round adds no member
                let mut seen = batch
                    .members
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .0
                    .len();
                loop {
                    tokio::task::yield_now().await;
                    let now = batch
                        .members
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .0
                        .len();
                    if now == seen {
                        break;
                    }
                    seen = now;
                }
                let values = {
                    let mut m = batch.members.lock().unwrap_or_else(|p| p.into_inner());
                    m.2 = true;
                    std::mem::take(&mut m.0)
                };
                self.close(shape, &batch);
                let rows = load(values).await?;
                let mut groups: std::collections::HashMap<String, Vec<Row>> =
                    std::collections::HashMap::new();
                for row in rows {
                    if let Some(k) = row.get(&link.target_field).and_then(BatchLink::key) {
                        groups.entry(k).or_default().push(row);
                    }
                }
                Ok(groups)
            })
            .await;
        match groups {
            Ok(g) => Ok(g.get(&key).cloned().unwrap_or_default()),
            Err(e) => Err(e.clone()),
        }
    }

    /// Forget `batch` as the open batch for `shape` (if it still is).
    fn close(&self, shape: &str, batch: &std::sync::Arc<Batch>) {
        let mut p = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if p.get(shape)
            .is_some_and(|b| std::sync::Arc::ptr_eq(b, batch))
        {
            p.remove(shape);
        }
    }
}

impl Model {
    /// Reads of this model can be batched across parents: no find or count
    /// hooks see (or reshape) the query.
    pub fn batchable_reads(&self) -> bool {
        !["beforeFind", "afterFind", "beforeCount"]
            .iter()
            .any(|h| self.methods.hooks.contains_key(*h))
    }
}
