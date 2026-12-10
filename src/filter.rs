//! Portable `where` trees → a sea-query `Condition` over column names, with
//! the Sequelize adapter's operator semantics (`docs/gqlize-spec/filters.md`
//! in gqlize-rs). Ids in the tree are raw keys: a projection (gqlize)
//! decodes its global ids before handing the tree over.

use std::cell::Cell;

use sea_query::Condition;
use sea_query::{Alias, Expr, ExprTrait, Query, SimpleExpr};

use crate::adapter::Backend;
use serde_json::{Map, Value};

use crate::definition::RelationshipKind;
use crate::entity::col;
use crate::model::{Model, Registry};
use crate::OrmError as Error;

/// Filter context: the database the condition runs on, and the registry
/// relationship quantifiers resolve against.
pub struct FilterCtx<'a> {
    pub backend: Backend,
    /// Needed for relationship quantifiers (scope filters only).
    pub registry: Option<&'a Registry>,
    /// Subquery alias counter (`_q0`, `_q1`, ...).
    pub aliases: Cell<usize>,
    /// Qualify the model's columns with this table alias (a condition in a
    /// JOIN's `ON`, where a bare column could name two tables).
    pub qualifier: Option<String>,
    /// The model's side tables ([`crate::side`]) are joined under their
    /// names (a [`crate::table::TableEntity`] read): a side field at the top
    /// level is read through the join, and its side recorded here. `None`
    /// (the default): a side field is read with a correlated subquery,
    /// which needs no join.
    pub side_joins: Option<std::cell::RefCell<Vec<String>>>,
}

impl<'a> FilterCtx<'a> {
    pub fn new(backend: Backend, registry: Option<&'a Registry>) -> Self {
        FilterCtx {
            backend,
            registry,
            aliases: Cell::new(0),
            qualifier: None,
            side_joins: None,
        }
    }

    /// A context for a statement that joins the model's sides under their
    /// names ([`Self::side_joins`]).
    pub fn joined(backend: Backend, registry: Option<&'a Registry>) -> Self {
        FilterCtx {
            side_joins: Some(Default::default()),
            ..Self::new(backend, registry)
        }
    }

    /// The sides a joined context's conditions named, in order.
    pub fn joined_sides(&self) -> Vec<String> {
        self.side_joins
            .as_ref()
            .map(|s| s.borrow().clone())
            .unwrap_or_default()
    }
}

/// The quantifiers a scope filter may use on a relationship (utilize
/// `parseQuantifier`): `some` / `none` / `every` on a collection, `is` /
/// `isNot` on a single relationship.
const QUANTIFIERS: &[&str] = &["some", "none", "every", "is", "isNot"];

/// `{some: {...}}` → `("some", inner)`.
pub fn parse_quantifier(v: &Value) -> Option<(&str, &Map<String, Value>)> {
    let o = v.as_object()?;
    if o.len() != 1 {
        return None;
    }
    let (k, inner) = o.iter().next()?;
    if !QUANTIFIERS.contains(&k.as_str()) {
        return None;
    }
    static EMPTY: std::sync::OnceLock<Map<String, Value>> = std::sync::OnceLock::new();
    Some((
        k.as_str(),
        inner
            .as_object()
            .unwrap_or_else(|| EMPTY.get_or_init(Map::new)),
    ))
}

/// What a filter's columns belong to: the model's own table (unaliased,
/// schema-qualified when it has a schema), or an alias (a JOIN's, or a
/// quantifier subquery's `_qN`).
#[derive(Clone, Copy)]
enum Parent<'p> {
    Table(&'p Model),
    Alias(&'p str),
}

impl Parent<'_> {
    /// `parent.column`: `schema.table.column` for a table, `alias.column`.
    fn column(&self, column: &str) -> sea_query::ColumnName {
        match self {
            Parent::Table(m) => m.column_name(column),
            Parent::Alias(a) => (Alias::new(*a), Alias::new(column)).into(),
        }
    }
}

/// Build the condition for `where` on `model`. `None`/`{}` is "everything".
pub fn condition(
    cx: &FilterCtx,
    model: &Model,
    where_: Option<&Value>,
) -> Result<Condition, Error> {
    match where_ {
        None | Some(Value::Null) => Ok(Condition::all()),
        Some(Value::Object(o)) => object(
            cx,
            model,
            o,
            match cx.qualifier.as_deref() {
                Some(q) => Parent::Alias(q),
                None => Parent::Table(model),
            },
        ),
        Some(other) => Err(Error::msg(format!("bad where: {other}"))),
    }
}

/// A relationship quantifier as a correlated subquery (the sequelize
/// adapter's `compileQuantifier`): `EXISTS` for `some` / `is`, `NOT EXISTS`
/// for `none` / `isNot`, and `NOT EXISTS (... AND NOT COALESCE(inner, FALSE))`
/// for `every`.
fn quantifier(
    cx: &FilterCtx,
    model: &Model,
    rel: &str,
    q: &str,
    inner: &Map<String, Value>,
    parent_ref: Parent<'_>,
) -> Result<Condition, Error> {
    let registry = cx
        .registry
        .ok_or_else(|| Error::msg("relationship quantifiers need the registry"))?;
    let assoc = &model.associations[rel];
    let many = assoc.kind.is_collection();
    let valid = if many {
        matches!(q, "some" | "none" | "every")
    } else {
        matches!(q, "is" | "isNot")
    };
    if !valid {
        return Err(Error::msg(format!(
            "Quantifier '{q}' is not valid for {} relationship '{rel}'. Use one of: {}.",
            assoc.kind.as_str(),
            if many {
                "some, none, every"
            } else {
                "is, isNot"
            }
        )));
    }
    let target = registry
        .model(&assoc.target)
        .ok_or_else(|| Error::msg(format!("unknown model {}", assoc.target)))?;
    if q == "every" && inner.is_empty() {
        return Ok(Condition::all());
    }
    let n = cx.aliases.get();
    cx.aliases.set(n + 1);
    let alias = format!("_q{n}");
    let col_of = |m: &Model, f: &str| {
        m.field(f)
            .map(|x| x.column.clone())
            .unwrap_or_else(|| f.to_string())
    };
    if assoc.is_btm() {
        // EXISTS (SELECT 1 FROM target _q WHERE _q.key IN (SELECT other FROM
        // join WHERE fk = parent.key) AND inner)
        let (_, fk, other) = assoc
            .join_columns(registry)
            .ok_or_else(|| Error::msg(format!("`{}.{rel}` has no join table", model.name)))?;
        let tk = assoc
            .target_key
            .clone()
            .unwrap_or_else(|| target.primary_key.clone());
        let tcol = col_of(target, &tk);
        let pcol = col_of(model, &assoc.source_key);
        let join_alias = format!("{alias}j");
        let join_table = assoc
            .join_table_name(registry)
            .ok_or_else(|| Error::msg(format!("`{}.{rel}` has no join table", model.name)))?;
        let link = Query::select()
            .column((Alias::new(&join_alias), Alias::new(&other)))
            .from_as(join_table, Alias::new(&join_alias))
            .and_where(
                Expr::col((Alias::new(&join_alias), Alias::new(&fk)))
                    .equals(parent_ref.column(&pcol)),
            )
            .to_owned();
        let mut sub = Query::select();
        sub.expr(Expr::val(1))
            .from_as(target.table_name(), Alias::new(&alias))
            .and_where(Expr::col((Alias::new(&alias), Alias::new(&tcol))).in_subquery(link));
        if !inner.is_empty() {
            let c = object(cx, target, inner, Parent::Alias(&alias))?;
            if q == "every" {
                let cond: SimpleExpr = c.into();
                sub.and_where(
                    Expr::expr(custom(cx.backend, "COALESCE(($1), FALSE)", [cond])).not(),
                );
            } else {
                sub.cond_where(c);
            }
        }
        let exists = Expr::exists(sub.to_owned());
        return Ok(match q {
            "some" => Condition::all().add(exists),
            _ => Condition::all().add(exists).not(),
        });
    }
    let (parent_col, target_col) = if assoc.kind == RelationshipKind::BelongsTo {
        (
            col_of(model, &assoc.foreign_key),
            col_of(target, &assoc.source_key),
        )
    } else {
        (
            col_of(model, &assoc.source_key),
            col_of(target, &assoc.foreign_key),
        )
    };
    let mut sub = Query::select();
    sub.expr(Expr::val(1))
        .from_as(target.table_name(), Alias::new(&alias))
        .cond_where(
            Expr::col((Alias::new(&alias), Alias::new(&target_col)))
                .equals(parent_ref.column(&parent_col)),
        );
    if !inner.is_empty() {
        let c = object(cx, target, inner, Parent::Alias(&alias))?;
        if q == "every" {
            let cond: SimpleExpr = c.into();
            sub.and_where(Expr::expr(custom(cx.backend, "COALESCE(($1), FALSE)", [cond])).not());
        } else {
            sub.cond_where(c);
        }
    }
    let exists = Expr::exists(sub.to_owned());
    Ok(match q {
        "some" | "is" => Condition::all().add(exists),
        _ => Condition::all().add(exists).not(),
    })
}

fn object(
    cx: &FilterCtx,
    model: &Model,
    o: &Map<String, Value>,
    parent_ref: Parent<'_>,
) -> Result<Condition, Error> {
    let mut all = Condition::all();
    for (key, v) in o {
        if model.field(key).is_none() {
            // a custom operator: its value → a `where` ANDed in its place
            // an exposed method's `where: "column"`: its value filters the column
            let declared = model
                .definition
                .expose
                .instance_methods
                .query
                .get(key)
                .and_then(|d| d.where_.as_ref());
            if let Some(Value::String(column)) = declared {
                let mut o = Map::new();
                o.insert(column.clone(), v.clone());
                all = all.add(object(cx, model, &o, parent_ref)?);
                continue;
            }
            if let Some(op) = model.methods.where_operators.get(key) {
                let replacement = op(v)?;
                if let Value::Object(r) = &replacement {
                    all = all.add(object(cx, model, r, parent_ref)?);
                }
                continue;
            }
            if key == "not" {
                if let Value::Object(inner) = v {
                    all = all.add(object(cx, model, inner, parent_ref)?.not());
                    continue;
                }
            }
            if model.associations.contains_key(key) {
                if let Some((q, inner)) = parse_quantifier(v) {
                    all = all.add(quantifier(cx, model, key, q, inner, parent_ref)?);
                    continue;
                }
            }
        }
        match key.as_str() {
            "and" | "or" => {
                let list = match v {
                    Value::Array(a) => a.clone(),
                    Value::Null => continue,
                    other => vec![other.clone()],
                };
                let mut parts = Vec::new();
                for item in &list {
                    if let Value::Object(io) = item {
                        if !io.is_empty() {
                            parts.push(object(cx, model, io, parent_ref)?);
                        }
                    }
                }
                if parts.is_empty() {
                    // Sequelize: an empty `or` is `0 = 1`, an empty `and` nothing
                    if key == "or" {
                        all = all.add(Expr::cust("0 = 1"));
                    }
                    continue;
                }
                let mut c = if key == "and" {
                    Condition::all()
                } else {
                    Condition::any()
                };
                for p in parts {
                    c = c.add(p);
                }
                all = all.add(c);
            }
            field => {
                let Some(meta) = model.field(field) else {
                    return Err(Error::msg(format!("unknown filter field {field}")));
                };
                let column = field_column(cx, model, meta, parent_ref);
                let Value::Object(ops) = v else {
                    if matches!(v, Value::Null) {
                        all = all.add(column.is_null());
                        continue;
                    }
                    return Err(Error::msg(format!("bad filter for {field}")));
                };
                if let Some(g) = crate::geometry::Geometry::from_data_type(&meta.data_type) {
                    let g = g.map_err(Error::msg)?;
                    for (op, value) in ops {
                        all = all.add(geometry_operator(
                            cx,
                            &g,
                            column.clone(),
                            &model.name,
                            field,
                            op,
                            value,
                        )?);
                    }
                    continue;
                }
                let bind = Bind::of(cx.backend, model, meta);
                for (op, value) in ops {
                    all = all.add(operator(
                        cx,
                        column.clone(),
                        op,
                        &typed(meta, value),
                        &bind,
                    )?);
                }
            }
        }
    }
    Ok(all)
}

/// A geometry column's operators: null checks (`eq` / `is` with `null`,
/// `ne` / `not` with `null`) and `withinDistance` (Postgres only).
fn geometry_operator(
    cx: &FilterCtx,
    g: &crate::geometry::Geometry,
    column: Expr,
    model: &str,
    field: &str,
    op: &str,
    v: &Value,
) -> Result<Condition, Error> {
    let e = match (op, v) {
        ("eq" | "is", Value::Null) => column.is_null(),
        ("ne" | "not", Value::Null) => column.is_not_null(),
        ("withinDistance", _) => {
            if cx.backend != Backend::Postgres {
                return Err(Error::msg(
                    "gqlize: the \"withinDistance\" operator requires the postgres dialect",
                ));
            }
            g.within(column, v)?
        }
        _ => {
            return Err(Error::msg(format!(
                "`{model}.{field}` is a geometry column: it can only be filtered by `withinDistance` or a null check, not `{op}`"
            )))
        }
    };
    Ok(Condition::all().add(e))
}

/// Values as the column's type: an integer column compares with numbers
/// (a decoded global id arrives as a string; Postgres will not compare
/// `integer = text`).
fn typed(meta: &crate::model::FieldMeta, v: &Value) -> Value {
    let integral = matches!(
        meta.data_type.name.as_str(),
        "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "MEDIUMINT"
    );
    // a DECIMAL / FLOAT compared with text (GraphQL's `String` decimals):
    // inlined as a quoted literal, as Sequelize sends it, which every
    // database reads as a number in a numeric comparison (Postgres will not
    // compare `numeric >= text` with a bound text parameter)
    let fractional = matches!(
        meta.data_type.name.as_str(),
        "DECIMAL" | "FLOAT" | "REAL" | "DOUBLE"
    );
    if fractional {
        return match v {
            Value::String(s) => serde_json::json!({ "$sql_literal": s }),
            Value::Array(a) => Value::Array(a.iter().map(|x| typed(meta, x)).collect()),
            other => other.clone(),
        };
    }
    if !integral {
        return v.clone();
    }
    match v {
        // not a number: inlined as a literal (as Sequelize sends it), so the
        // database reports the bad value itself
        Value::String(s) => s
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| serde_json::json!({ "$sql_literal": s })),
        Value::Array(a) => Value::Array(a.iter().map(|x| typed(meta, x)).collect()),
        other => other.clone(),
    }
}

/// How a column's filter values are bound. A date, time, uuid or JSON
/// column compares with a value of its own type (Postgres has no
/// `timestamptz < text`, `uuid = text` or `jsonb = text`, and SQLite keeps a
/// uuid as a blob): the value is converted as a write would convert it
/// ([`crate::convert::to_db_value`], with the column's real type, so a
/// `timestamptz` compares as an instant, never through the session's time
/// zone). A value that does not parse is inlined as a quoted literal, as
/// Sequelize sends it, so the database reports it. Other columns bind as
/// before ([`json_to_expr`]).
struct Bind {
    ty: Option<sea_query::ColumnType>,
    /// Compare a JSON column as `jsonb` (Postgres: `json` has no `=`).
    jsonb: bool,
}

impl Bind {
    fn of(backend: Backend, model: &Model, meta: &crate::model::FieldMeta) -> Bind {
        use sea_query::ColumnType as T;
        let ty = model
            .entity
            .as_ref()
            .filter(|_| model.side_name(&meta.name).is_none())
            .and_then(|e| e.0.columns().into_iter().find(|c| c.name == meta.column))
            .map(|c| c.ty)
            .unwrap_or_else(|| crate::convert::column_type(&meta.data_type));
        let typed = matches!(
            ty,
            T::DateTime
                | T::Timestamp
                | T::TimestampWithTimeZone
                | T::Date
                | T::Time
                | T::Uuid
                | T::Json
                | T::JsonBinary
        );
        Bind {
            jsonb: backend == Backend::Postgres && matches!(ty, T::Json | T::JsonBinary),
            ty: typed.then_some(ty),
        }
    }

    fn value(&self, v: &Value) -> SimpleExpr {
        let Some(ty) = &self.ty else {
            return json_to_expr(v);
        };
        let e = match crate::convert::to_db_value(ty, v) {
            Ok(d) => Expr::value(d),
            Err(_) => match v {
                Value::String(s) => Expr::cust(sql_literal(s)),
                other => json_to_expr(other),
            },
        };
        if self.jsonb {
            Expr::cust_with_exprs("CAST($1 AS jsonb)", [e])
        } else {
            e
        }
    }

    fn list(&self, v: &Value) -> Vec<SimpleExpr> {
        match v {
            Value::Array(a) => a.iter().map(|x| self.value(x)).collect(),
            Value::Null => vec![],
            other => vec![self.value(other)],
        }
    }

    fn column(&self, c: Expr) -> Expr {
        if self.jsonb {
            Expr::cust_with_exprs("CAST($1 AS jsonb)", [c])
        } else {
            c
        }
    }
}

/// `Expr::cust_with_exprs` with `$1`, `$2`, ... in any backend: Postgres
/// numbers its placeholders, SQLite and MySQL take `?` in order.
fn custom<T: Into<String>, I: IntoIterator<Item = SimpleExpr>>(
    backend: Backend,
    tpl: T,
    exprs: I,
) -> SimpleExpr {
    let tpl: String = tpl.into();
    let exprs: Vec<SimpleExpr> = exprs.into_iter().collect();
    if backend == Backend::Postgres {
        return Expr::cust_with_exprs(tpl, exprs);
    }
    // `$n` → `?`, with the expressions reordered to match
    let mut order = Vec::new();
    let mut out = String::new();
    let mut chars = tpl.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '$' && chars.peek().is_some_and(|d| d.is_ascii_digit()) {
            let mut n = String::new();
            while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                n.push(*d);
                chars.next();
            }
            order.push(n.parse::<usize>().unwrap_or(1) - 1);
            out.push('?');
        } else {
            out.push(ch);
        }
    }
    let ordered: Vec<SimpleExpr> = order.into_iter().map(|i| exprs[i].clone()).collect();
    Expr::cust_with_exprs(out, ordered)
}

/// An SQL string literal (quotes doubled).
fn sql_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn json_to_expr(v: &Value) -> SimpleExpr {
    if let Some(Value::String(lit)) = v.get("$sql_literal") {
        return Expr::cust(sql_literal(lit));
    }
    match v {
        Value::Null => Expr::value(sea_query::Value::String(None)),
        Value::Bool(b) => Expr::value(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Expr::value(i),
            None => Expr::value(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => Expr::value(s.clone()),
        other => Expr::value(other.to_string()),
    }
}

/// The alias the model's columns take here: [`FilterCtx::qualifier`] at
/// the top level (not inside a quantifier's subquery).
fn qualified<'q>(cx: &'q FilterCtx, parent_ref: Parent<'_>) -> Option<&'q str> {
    match parent_ref {
        Parent::Alias(a) => cx.qualifier.as_deref().filter(|q| *q == a),
        Parent::Table(_) => None,
    }
}

/// A field's column where the filter reads it: the owner's column (bare, or
/// qualified by the context's alias), or a side field's
/// ([`crate::side`]): through the side's join at the top level of a joined
/// read ([`FilterCtx::side_joins`]), else a subquery correlated to the
/// parent row's key.
fn field_column(
    cx: &FilterCtx,
    model: &Model,
    meta: &crate::model::FieldMeta,
    parent_ref: Parent<'_>,
) -> Expr {
    let Some(side) = model.side_name(&meta.name).and_then(|s| model.sides.get(s)) else {
        return qcol(qualified(cx, parent_ref), &meta.column);
    };
    if let (Parent::Table(_), Some(used)) = (parent_ref, &cx.side_joins) {
        let mut used = used.borrow_mut();
        if !used.contains(&side.name) {
            used.push(side.name.clone());
        }
        return Expr::col((
            Alias::new(&side.name),
            Alias::new(side.alias_of(&meta.column)),
        ));
    }
    let n = cx.aliases.get();
    cx.aliases.set(n + 1);
    crate::side::scalar(
        side,
        &meta.column,
        &format!("_s{n}"),
        Expr::col(parent_ref.column(&side.owner_key)),
    )
}

/// A column, qualified when asked.
pub fn qcol(qualifier: Option<&str>, column: &str) -> Expr {
    match qualifier {
        Some(q) => Expr::col((Alias::new(q), Alias::new(column))),
        None => col(column),
    }
}

fn operator(
    cx: &FilterCtx,
    column: Expr,
    op: &str,
    v: &Value,
    bind: &Bind,
) -> Result<Condition, Error> {
    let raw = || column.clone();
    // the column as its values compare (a JSON column as `jsonb`)
    let c = || bind.column(raw());
    let json_to_expr = |v: &Value| bind.value(v);
    let list = |v: &Value| bind.list(v);
    let text = || match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let e: SimpleExpr = match op {
        "eq" => {
            if matches!(v, Value::Null) {
                c().is_null()
            } else {
                c().eq(json_to_expr(v))
            }
        }
        "ne" => {
            if matches!(v, Value::Null) {
                c().is_not_null()
            } else {
                c().ne(json_to_expr(v))
            }
        }
        "gt" => c().gt(json_to_expr(v)),
        "gte" => c().gte(json_to_expr(v)),
        "lt" => c().lt(json_to_expr(v)),
        "lte" => c().lte(json_to_expr(v)),
        // `IS` takes a literal (`IS NULL`, `IS TRUE`), never a parameter
        "is" => match v {
            Value::Null => c().is_null(),
            Value::Bool(b) => custom(
                cx.backend,
                if *b { "$1 IS TRUE" } else { "$1 IS FALSE" },
                [c()],
            ),
            other => c().eq(json_to_expr(other)),
        },
        // Sequelize: `not` is `IS NOT` for null and booleans, `!=` otherwise
        "not" => match v {
            Value::Null => c().is_not_null(),
            Value::Bool(b) => custom(
                cx.backend,
                if *b {
                    "$1 IS NOT TRUE"
                } else {
                    "$1 IS NOT FALSE"
                },
                [c()],
            ),
            other => c().ne(json_to_expr(other)),
        },
        "like" => raw().like(text()),
        "notLike" => raw().not_like(text()),
        "iLike" | "notILike" => {
            let pattern = text();
            let e = if cx.backend == Backend::Postgres {
                custom(
                    cx.backend,
                    format!(
                        "$1 {} $2",
                        if op == "iLike" { "ILIKE" } else { "NOT ILIKE" }
                    ),
                    [raw(), Expr::value(pattern)],
                )
            } else if op == "iLike" {
                raw().like(pattern)
            } else {
                raw().not_like(pattern)
            };
            e
        }
        // no escaping: `%` and `_` in the value stay wildcards (as in gqlize)
        "startsWith" => raw().like(format!("{}%", text())),
        "endsWith" => raw().like(format!("%{}", text())),
        "substring" => raw().like(format!("%{}%", text())),
        "in" => {
            let l = list(v);
            if l.is_empty() {
                // Sequelize renders `IN (NULL)`: matches nothing
                Expr::cust("0 = 1")
            } else {
                c().is_in(l)
            }
        }
        "notIn" => {
            let l = list(v);
            if l.is_empty() {
                return Ok(Condition::all());
            }
            c().is_not_in(l)
        }
        "between" | "notBetween" => {
            // only the first two values are read; missing ones are NULL
            let mut it = list(v).into_iter();
            let a = it.next().unwrap_or_else(|| json_to_expr(&Value::Null));
            let b = it.next().unwrap_or_else(|| json_to_expr(&Value::Null));
            if op == "between" {
                c().between(a, b)
            } else {
                c().not_between(a, b)
            }
        }
        "contains" | "contained" | "overlap" | "adjacent" | "strictLeft" | "strictRight"
        | "noExtendRight" | "noExtendLeft" | "regexp" | "notRegexp" | "iRegexp" | "notIRegexp" => {
            if cx.backend != Backend::Postgres {
                return Err(Error::msg(format!(
                    "gqlize: the \"{op}\" operator requires the postgres dialect"
                )));
            }
            let sql_op = match op {
                "contains" => "@>",
                "contained" => "<@",
                "overlap" => "&&",
                "adjacent" => "-|-",
                "strictLeft" => "<<",
                "strictRight" => ">>",
                "noExtendRight" => "&<",
                "noExtendLeft" => "&>",
                "regexp" => "~",
                "notRegexp" => "!~",
                "iRegexp" => "~*",
                _ => "!~*",
            };
            // Sequelize: `contains` / `contained` take an `ARRAY[...]`; the
            // range operators a range literal (an untyped string)
            let regex = matches!(op, "regexp" | "notRegexp" | "iRegexp" | "notIRegexp");
            let rhs = match (op, v) {
                // a pattern is text, whatever the column
                _ if regex => self::json_to_expr(v),
                // a JSON column: `jsonb @> jsonb`, the value as given
                ("contains" | "contained", _) if bind.jsonb => json_to_expr(v),
                ("contains" | "contained", Value::Array(items)) => {
                    // inlined, as Sequelize does (`ARRAY['a']`); sea-query
                    // would read a bracketed placeholder as a quoted name
                    let parts: Vec<String> = items
                        .iter()
                        .map(|i| match i {
                            Value::String(s) => sql_literal(s),
                            Value::Number(n) => n.to_string(),
                            Value::Bool(b) => b.to_string().to_uppercase(),
                            Value::Null => "NULL".into(),
                            other => sql_literal(&other.to_string()),
                        })
                        .collect();
                    Expr::cust(format!("ARRAY[{}]", parts.join(",")))
                }
                (_, Value::Array(items)) => {
                    let parts: Vec<String> = items
                        .iter()
                        .map(|i| match i {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .collect();
                    Expr::cust(sql_literal(&format!("[{})", parts.join(","))))
                }
                (_, other) => json_to_expr(other),
            };
            let lhs = if regex { raw() } else { c() };
            custom(cx.backend, format!("$1 {sql_op} $2"), [lhs, rhs])
        }
        other => return Err(Error::msg(format!("unknown operator `{other}`"))),
    };
    Ok(Condition::all().add(e))
}
