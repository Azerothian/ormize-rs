//! Reads over the registry through SeaORM: lists (filter, order, page),
//! counts, required-relationship filters, related rows. GraphQL-free: offsets
//! and limits arrive decided (a projection turns cursors into them).

use sea_orm::sea_query::{Alias, Expr, ExprTrait, Query};
use sea_orm::{Condition, DbBackend};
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

/// One list read.
#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    pub where_: Option<Value>,
    /// `(field, descending)`, in order. The primary key tiebreaker is added.
    pub order: Vec<(String, bool)>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
    pub required: Vec<Required>,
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
    pub backend: DbBackend,
    /// The read cache's `vary` for this caller. With `vary` configured, a
    /// reader without one does not use the cache.
    pub vary: Option<Value>,
}

impl<'a> Reader<'a> {
    pub fn new(registry: &'a Registry, backend: DbBackend) -> Self {
        Reader {
            registry,
            backend,
            vary: None,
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
            .ok_or_else(|| OrmError::msg(format!("model `{}` has no SeaORM entity", m.name)))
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
        let mut c = Condition::all().add(filter::condition(&cx, m, where_)?);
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
            .from(Alias::new(&target.table))
            .cond_where(link)
            .cond_where(inner)
            .to_owned();
        Ok(Condition::all().add(Expr::exists(sub)))
    }

    /// ORDER BY the requested fields, then the primary key `ASC` unless the
    /// last entry already is the primary key (gqlize's tiebreaker).
    pub fn order(
        &self,
        m: &Model,
        order: &[(String, bool)],
    ) -> Result<Vec<(String, bool)>, OrmError> {
        let mut out = Vec::new();
        for (field, desc) in expand_order(m, order) {
            let f = m
                .field(&field)
                .ok_or_else(|| OrmError::msg(format!("`{}` has no field `{field}`", m.name)))?;
            out.push((f.column.clone(), desc));
        }
        if m.primary_keys.len() > 1 {
            for k in &m.primary_keys {
                let c = &m.field(k).expect("pk field").column;
                if !out.iter().any(|(x, _)| x == c) {
                    out.push((c.clone(), false));
                }
            }
            return Ok(out);
        }
        let pk = &m.field(&m.primary_key).expect("pk field").column;
        if out.last().is_none_or(|(c, _)| c != pk) {
            out.push((pk.clone(), false));
        }
        Ok(out)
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
        if !matches!(db, Db::Conn(_)) || (cache.options.vary.is_some() && self.vary.is_none()) {
            return None;
        }
        // a window count rides on its find: it is admitted as one
        let admitted_as = if operation == "count" && q.no_count_hooks {
            "findAll"
        } else {
            operation
        };
        let ttl = cache.admits(m, admitted_as)?;
        let shape = serde_json::json!([
            operation,
            m.name,
            q.where_,
            q.order,
            q.limit,
            q.offset,
            format!("{:?}", q.required),
            format!("{:?}", q.extra),
            format!("{:?}", q.deleted),
            q.no_before_find,
            q.no_count_hooks,
            self.vary,
        ])
        .to_string();
        Some((cache, ttl, shape))
    }

    /// A find: `beforeFind`, the query, `afterFind` (or the read cache's
    /// answer for it).
    pub async fn list(&self, db: Db<'_>, model: &str, q: &ListQuery) -> Result<Vec<Row>, OrmError> {
        let m = self.model(model)?;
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
        let condition = self.condition_deleted(
            m,
            q.where_.as_ref(),
            &q.required,
            q.extra.as_ref(),
            q.deleted,
        )?;
        let find = Find {
            condition,
            order: self.order(m, &q.order)?,
            limit: q.limit,
            offset: q.offset,
        };
        let rows = self.entity(m)?.find(db, find).await?;
        Ok(rows.into_iter().map(|r| to_fields(m, r)).collect())
    }

    /// A count: `beforeCount` (it sees `{where}`), the query, `afterCount`
    /// (or the read cache's answer for it).
    pub async fn count(&self, db: Db<'_>, model: &str, q: &ListQuery) -> Result<u64, OrmError> {
        let m = self.model(model)?;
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
        let hooks = !q.no_count_hooks
            && (m.methods.hooks.contains_key("beforeCount")
                || m.methods.hooks.contains_key("afterCount"));
        let mut where_ = q.where_.clone();
        if hooks && m.methods.hooks.contains_key("beforeCount") {
            let mut v = serde_json::json!({ "where": where_ });
            m.run_hooks(&["beforeCount"], &mut v)?;
            where_ = v.get("where").cloned().filter(|w| !w.is_null());
        }
        let condition =
            self.condition_deleted(m, where_.as_ref(), &q.required, q.extra.as_ref(), q.deleted)?;
        let n = self.entity(m)?.count(db, condition).await?;
        if hooks && m.methods.hooks.contains_key("afterCount") {
            let mut v = Value::from(n);
            m.run_hooks(&["afterCount"], &mut v)?;
            return Ok(v.as_u64().unwrap_or(n));
        }
        Ok(n)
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
            let (table, fk, other) = assoc.join_columns(self.registry).ok_or_else(|| {
                OrmError::msg(format!("`{}.{rel}` has no join table", parent.name))
            })?;
            let tk = assoc.target_key.as_deref().unwrap_or(&target.primary_key);
            let tcol = &target
                .field(tk)
                .ok_or_else(|| OrmError::msg("bad target key"))?
                .column;
            let sub = Query::select()
                .column(Alias::new(&other))
                .from(Alias::new(&table))
                .and_where(Expr::col(Alias::new(&fk)).eq(value_expr(&value)))
                .to_owned();
            return Ok(Some(Condition::all().add(
                Expr::col((Alias::new(&target.table), Alias::new(tcol))).in_subquery(sub),
            )));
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
        let (table, fk, other) = assoc
            .join_columns(registry)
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
            .from_as(Alias::new(&table), Alias::new("_j"))
            .and_where(
                Expr::col((Alias::new("_j"), Alias::new(&fk)))
                    .equals((Alias::new(&parent.table), Alias::new(pcol))),
            )
            .to_owned();
        return Ok(Condition::all()
            .add(Expr::col((Alias::new(&target.table), Alias::new(tcol))).in_subquery(sub)));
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
    Ok(Condition::all().add(
        Expr::col((Alias::new(&target.table), Alias::new(t_col)))
            .equals((Alias::new(&parent.table), Alias::new(p_col))),
    ))
}

fn value_expr(value: &Value) -> sea_orm::sea_query::SimpleExpr {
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
pub fn to_fields(m: &Model, row: Map<String, Value>) -> Row {
    let mut out = Row::new();
    for f in m.fields.values() {
        out.insert(
            f.name.clone(),
            row.get(&f.column).cloned().unwrap_or(Value::Null),
        );
    }
    out
}

/// A field-keyed row → a column-keyed row (for writes).
pub fn to_columns(m: &Model, row: &Row) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in row {
        if let Some(f) = m.field(k) {
            out.insert(f.column.clone(), v.clone());
        }
    }
    out
}
