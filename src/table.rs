//! A model's table run from its metadata alone: sea-query statements over
//! any [`crate::adapter`]. This is how models from gqlize `Definition`s and
//! Diesel tables run (a SeaORM entity uses its own query API instead).

use sea_query::{
    Alias, ColumnDef, ColumnType, Condition, Expr, ExprTrait, Order, Query, SimpleExpr,
    TableCreateStatement,
};
use serde_json::{Map, Value};

use crate::adapter::{query_u64, Backend, BoxFut, ColumnSpec, Db};
use crate::convert::{column_type, from_db_value, to_db_value};
use crate::entity::{DynEntity, Find};
use crate::geometry::{decode_type, Geometry};
use crate::model::{Model, Registry};
use crate::OrmError;

/// One column of a [`TableEntity`].
#[derive(Debug, Clone)]
pub struct TableColumn {
    pub name: String,
    pub ty: ColumnType,
    pub primary_key: bool,
    pub auto_increment: bool,
    pub not_null: bool,
    pub unique: bool,
}

/// A table as statements name it: `schema.table` with a schema, else the
/// bare table.
pub fn table_name(schema: Option<&str>, table: &str) -> sea_query::TableName {
    match schema {
        Some(s) => (Alias::new(s), Alias::new(table)).into(),
        None => Alias::new(table).into(),
    }
}

/// A column qualified by its table: `schema.table.column` with a schema,
/// else `table.column`.
pub fn column_name(schema: Option<&str>, table: &str, column: &str) -> sea_query::ColumnName {
    match schema {
        Some(s) => (Alias::new(s), Alias::new(table), Alias::new(column)).into(),
        None => (Alias::new(table), Alias::new(column)).into(),
    }
}

/// A column of `table` (a name from [`table_name`]).
pub fn column_of(table: sea_query::TableName, column: &str) -> sea_query::ColumnName {
    use sea_query::IntoIden;
    sea_query::ColumnName(Some(table), Alias::new(column).into_iden())
}

/// A table described by its columns.
#[derive(Debug, Clone)]
pub struct TableEntity {
    pub table: String,
    /// The schema the table lives in; `None` leaves it unqualified.
    pub schema: Option<String>,
    pub columns: Vec<TableColumn>,
    /// The columns as their reads decode them (a geometry column's GeoJSON
    /// as `Json`).
    specs: Vec<ColumnSpec>,
    /// Each column's PostGIS declaration, when it is a geometry column.
    geo: Vec<Option<Geometry>>,
    /// Optional SQL `DEFAULT` value per column (for `CREATE TABLE`).
    defaults: Vec<Option<sea_query::Value>>,
    /// The model's side tables ([`crate::side`]), LEFT JOINed by reads.
    sides: Vec<crate::side::SideJoin>,
}

impl TableEntity {
    pub fn new(table: impl Into<String>, columns: Vec<TableColumn>) -> Self {
        let specs = columns
            .iter()
            .map(|c| ColumnSpec::new(c.name.clone(), decode_type(&c.ty)))
            .collect();
        let geo = columns
            .iter()
            .map(|c| Geometry::from_column_type(&c.ty))
            .collect();
        let defaults = vec![None; columns.len()];
        TableEntity {
            table: table.into(),
            schema: None,
            columns,
            specs,
            geo,
            defaults,
            sides: Vec::new(),
        }
    }

    /// The side tables a read of this table joins.
    pub fn sides(&self) -> &[crate::side::SideJoin] {
        &self.sides
    }

    /// The same table with side tables ([`crate::side`]).
    pub fn with_sides(mut self, sides: Vec<crate::side::SideJoin>) -> Self {
        self.sides = sides;
        self
    }

    fn side(&self, name: &str) -> Result<&crate::side::SideJoin, OrmError> {
        self.sides
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| OrmError::msg(format!("{} has no side table `{name}`", self.table)))
    }

    /// LEFT JOIN the sides `names` (each once, under its name) onto `s`.
    fn join_sides(
        &self,
        s: &mut sea_query::SelectStatement,
        names: &[&str],
    ) -> Result<(), OrmError> {
        let mut seen: Vec<&str> = Vec::new();
        for n in names {
            if seen.contains(n) {
                continue;
            }
            seen.push(n);
            let side = self.side(n)?;
            side.join(
                s,
                n,
                Expr::col(column_name(
                    self.schema.as_deref(),
                    &self.table,
                    &side.owner_key,
                )),
            );
        }
        Ok(())
    }

    /// The same table in `schema` (`None`: unqualified).
    pub fn with_schema(mut self, schema: Option<impl Into<String>>) -> Self {
        self.schema = schema.map(Into::into);
        self
    }

    /// The table as statements name it.
    pub fn table_name(&self) -> sea_query::TableName {
        table_name(self.schema.as_deref(), &self.table)
    }

    /// Whether any column is a PostGIS geometry column.
    pub fn has_geometry(&self) -> bool {
        self.geo.iter().any(Option::is_some)
    }

    /// Geometry columns need Postgres.
    fn require_backend(&self, backend: Backend) -> Result<(), OrmError> {
        crate::geometry::require_postgres(
            &self.table,
            self.columns.iter().map(|c| (c.name.as_str(), &c.ty)),
            backend,
        )
    }

    /// A column as reads select it: a geometry column as its GeoJSON.
    fn read_expr(&self, i: usize) -> SimpleExpr {
        let c = Expr::col(Alias::new(&self.columns[i].name));
        match &self.geo[i] {
            Some(g) => g.select(c),
            None => c,
        }
    }

    /// A model's table: one column per field.
    pub fn of(m: &Model) -> Self {
        let mut columns = Vec::with_capacity(m.fields.len());
        let mut defaults = Vec::with_capacity(m.fields.len());
        // a side table's fields are read through its join
        for f in m.fields.values().filter(|f| m.side_name(&f.name).is_none()) {
            let ty = column_type(&f.data_type);
            let default = f
                .default_value
                .as_ref()
                .filter(|_| Geometry::from_column_type(&ty).is_none())
                .and_then(|v| to_db_value(&ty, v).ok());
            columns.push(TableColumn {
                name: f.column.clone(),
                ty,
                primary_key: f.primary_key,
                auto_increment: f.auto_increment,
                not_null: f.primary_key || f.ddl_not_null,
                unique: f.unique,
            });
            defaults.push(default);
        }
        let mut entity = TableEntity::new(m.table.clone(), columns)
            .with_schema(m.schema.clone())
            .with_sides(m.side_joins());
        entity.defaults = defaults;
        entity
    }

    /// A `belongsToMany` join table without a model: its two keys (typed as
    /// the keys they point at) and, when set, its timestamps.
    pub fn join(
        table: &str,
        keys: [(&str, ColumnType); 2],
        timestamps: Option<&(String, String)>,
    ) -> Self {
        let mut columns: Vec<TableColumn> = keys
            .into_iter()
            .map(|(name, ty)| TableColumn {
                name: name.to_string(),
                ty,
                primary_key: true,
                auto_increment: false,
                not_null: true,
                unique: false,
            })
            .collect();
        if let Some((c, u)) = timestamps {
            for n in [c, u] {
                columns.push(TableColumn {
                    name: n.clone(),
                    ty: ColumnType::DateTime,
                    primary_key: false,
                    auto_increment: false,
                    not_null: true,
                    unique: false,
                });
            }
        }
        TableEntity::new(table, columns)
    }

    fn column(&self, name: &str) -> Result<&TableColumn, OrmError> {
        self.columns
            .iter()
            .find(|c| c.name == name)
            .ok_or_else(|| OrmError::msg(format!("{} has no column `{name}`", self.table)))
    }

    fn row(&self, values: Vec<sea_query::Value>) -> Map<String, Value> {
        self.columns
            .iter()
            .zip(values)
            .map(|(c, v)| (c.name.clone(), from_db_value(v)))
            .collect()
    }

    fn values(&self, values: Map<String, Value>) -> Result<Vec<(Alias, SimpleExpr)>, OrmError> {
        values
            .into_iter()
            .map(|(col, v)| {
                let i = self
                    .columns
                    .iter()
                    .position(|c| c.name == col)
                    .ok_or_else(|| {
                        OrmError::msg(format!("{} has no column `{col}`", self.table))
                    })?;
                let e = match &self.geo[i] {
                    Some(g) => g.write(&v)?,
                    None => SimpleExpr::from(to_db_value(&self.columns[i].ty, &v)?),
                };
                Ok((Alias::new(col), e))
            })
            .collect()
    }

    fn select(&self) -> sea_query::SelectStatement {
        let mut q = Query::select();
        q.from(self.table_name());
        for (i, c) in self.columns.iter().enumerate() {
            if self.geo[i].is_some() {
                q.expr_as(self.read_expr(i), Alias::new(&c.name));
            } else {
                q.column(Alias::new(&c.name));
            }
        }
        q
    }

    async fn insert_row(
        &self,
        db: Db<'_>,
        values: Map<String, Value>,
    ) -> Result<Map<String, Value>, OrmError> {
        let backend = db.backend();
        self.require_backend(backend)?;
        let given_pk: Vec<(String, Value)> = self
            .columns
            .iter()
            .filter(|c| c.primary_key)
            .filter_map(|c| values.get(&c.name).map(|v| (c.name.clone(), v.clone())))
            .collect();
        let pairs = self.values(values)?;
        let mut q = Query::insert();
        q.into_table(self.table_name());
        if pairs.is_empty() {
            q.or_default_values();
        } else {
            let (cols, vals): (Vec<_>, Vec<_>) = pairs.into_iter().unzip();
            q.columns(cols);
            q.values(vals).map_err(|e| OrmError::msg(e.to_string()))?;
        }
        if backend.returning() {
            // a geometry column comes back as its GeoJSON, under its name
            q.returning(Query::returning().exprs((0..self.columns.len()).map(|i| {
                let e = self.read_expr(i);
                if self.geo[i].is_some() {
                    Expr::cust_with_exprs(
                        "$1 AS $2",
                        [e, Expr::col(Alias::new(&self.columns[i].name))],
                    )
                } else {
                    e
                }
            })));
            let rows = db.query(backend.build(&q), &self.specs).await?;
            return rows.into_iter().next().map(|r| self.row(r)).ok_or_else(|| {
                OrmError::msg(format!("INSERT into {} returned no row", self.table))
            });
        }
        // MySQL: read the row back by its key
        let r = db.execute(backend.build(&q)).await?;
        let mut key = Condition::all();
        let pks: Vec<&TableColumn> = self.columns.iter().filter(|c| c.primary_key).collect();
        for c in &pks {
            let v = match given_pk.iter().find(|(n, _)| n == &c.name) {
                Some((_, v)) => to_db_value(&c.ty, v)?,
                None if c.auto_increment || pks.len() == 1 => {
                    to_db_value(&c.ty, &Value::from(r.last_insert_id))?
                }
                None => {
                    return Err(OrmError::msg(format!(
                        "INSERT into {}: no value for key `{}`",
                        self.table, c.name
                    )))
                }
            };
            key = key.add(Expr::col(Alias::new(&c.name)).eq(v));
        }
        let mut sel = self.select();
        sel.cond_where(key).limit(1);
        let rows = db.query(backend.build(&sel), &self.specs).await?;
        rows.into_iter()
            .next()
            .map(|r| self.row(r))
            .ok_or_else(|| OrmError::msg(format!("the row inserted into {} is gone", self.table)))
    }
}

impl DynEntity for TableEntity {
    fn table(&self) -> &str {
        &self.table
    }

    fn find<'a>(
        &'a self,
        db: Db<'a>,
        q: Find,
    ) -> BoxFut<'a, Result<Vec<Map<String, Value>>, OrmError>> {
        Box::pin(async move {
            self.require_backend(db.backend())?;
            let mut s = self.select();
            let mut specs = std::borrow::Cow::Borrowed(&self.specs);
            if !self.sides.is_empty() {
                // the sides read, then those only the condition or the order names
                let read: Vec<&str> = match &q.sides {
                    None => self.sides.iter().map(|x| x.name.as_str()).collect(),
                    Some(l) => l.iter().map(String::as_str).collect(),
                };
                let mut joined = read.clone();
                joined.extend(q.joins.iter().map(String::as_str));
                for (col, _) in &q.order {
                    if self.column(col).is_err() {
                        if let Some(x) = self
                            .sides
                            .iter()
                            .find(|x| x.columns.iter().any(|c| &x.alias_of(&c.name) == col))
                        {
                            joined.push(x.name.as_str());
                        }
                    }
                }
                self.join_sides(&mut s, &joined)?;
                let mut all = self.specs.clone();
                for n in &read {
                    let side = self.side(n)?;
                    for spec in side.specs() {
                        s.expr_as(
                            Expr::col((Alias::new(*n), Alias::new(&spec.name))),
                            Alias::new(&spec.name),
                        );
                        all.push(spec);
                    }
                }
                specs = std::borrow::Cow::Owned(all);
            }
            s.cond_where(q.condition);
            for (col, desc) in &q.order {
                let dir = if *desc { Order::Desc } else { Order::Asc };
                if self.column(col).is_err() {
                    if let Some(x) = self
                        .sides
                        .iter()
                        .find(|x| x.columns.iter().any(|c| &x.alias_of(&c.name) == col))
                    {
                        s.order_by((Alias::new(&x.name), Alias::new(col)), dir);
                        continue;
                    }
                }
                self.column(col)?;
                s.order_by(column_name(self.schema.as_deref(), &self.table, col), dir);
            }
            if let Some(l) = q.limit {
                s.limit(l);
            }
            if let Some(o) = q.offset {
                if q.limit.is_none() && db.backend() != Backend::Postgres {
                    // SQLite and MySQL need a LIMIT before an OFFSET
                    s.limit(i64::MAX as u64);
                }
                s.offset(o);
            }
            let rows = db.query(db.backend().build(&s), &specs).await?;
            if self.sides.is_empty() {
                return Ok(rows.into_iter().map(|r| self.row(r)).collect());
            }
            Ok(rows
                .into_iter()
                .map(|r| {
                    specs
                        .iter()
                        .zip(r)
                        .map(|(c, v)| (c.name.clone(), from_db_value(v)))
                        .collect()
                })
                .collect())
        })
    }

    fn columns(&self) -> Vec<ColumnSpec> {
        self.specs.clone()
    }

    fn count_sides<'a>(
        &'a self,
        db: Db<'a>,
        condition: Condition,
        sides: Vec<String>,
    ) -> BoxFut<'a, Result<u64, OrmError>> {
        if sides.is_empty() {
            return self.count(db, condition);
        }
        Box::pin(async move {
            let mut s = Query::select();
            s.expr_as(Expr::cust("COUNT(*)"), Alias::new("n"))
                .from(self.table_name());
            let names: Vec<&str> = sides.iter().map(String::as_str).collect();
            self.join_sides(&mut s, &names)?;
            s.cond_where(condition);
            query_u64(db, db.backend().build(&s)).await
        })
    }

    fn count<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>> {
        Box::pin(async move {
            let mut s = Query::select();
            s.expr_as(Expr::cust("COUNT(*)"), Alias::new("n"))
                .from(self.table_name())
                .cond_where(condition);
            query_u64(db, db.backend().build(&s)).await
        })
    }

    fn insert<'a>(
        &'a self,
        db: Db<'a>,
        values: Map<String, Value>,
    ) -> BoxFut<'a, Result<Map<String, Value>, OrmError>> {
        Box::pin(self.insert_row(db, values))
    }

    fn update<'a>(
        &'a self,
        db: Db<'a>,
        values: Map<String, Value>,
        condition: Condition,
    ) -> BoxFut<'a, Result<u64, OrmError>> {
        Box::pin(async move {
            if values.is_empty() {
                return Ok(0);
            }
            self.require_backend(db.backend())?;
            let mut q = Query::update();
            q.table(self.table_name())
                .values(self.values(values)?)
                .cond_where(condition);
            Ok(db.execute(db.backend().build(&q)).await?.rows_affected)
        })
    }

    fn delete<'a>(&'a self, db: Db<'a>, condition: Condition) -> BoxFut<'a, Result<u64, OrmError>> {
        Box::pin(async move {
            let mut q = Query::delete();
            q.from_table(self.table_name()).cond_where(condition);
            Ok(db.execute(db.backend().build(&q)).await?.rows_affected)
        })
    }

    fn create_table(&self, backend: Backend) -> TableCreateStatement {
        let mut t = sea_query::Table::create();
        t.table(self.table_name()).if_not_exists();
        let pks: Vec<&TableColumn> = self.columns.iter().filter(|c| c.primary_key).collect();
        for (i, c) in self.columns.iter().enumerate() {
            let mut d = ColumnDef::new_with_type(Alias::new(&c.name), c.ty.clone());
            if c.not_null {
                d.not_null();
            }
            if c.unique && !c.primary_key {
                d.unique_key();
            }
            if let Some(Some(v)) = self.defaults.get(i) {
                d.default(v.clone());
            }
            if pks.len() == 1 && c.primary_key {
                d.primary_key();
                if c.auto_increment {
                    d.auto_increment();
                }
            }
            t.col(&mut d);
        }
        if pks.len() > 1 {
            let mut k = sea_query::Index::create();
            for c in &pks {
                k.col(Alias::new(&c.name));
            }
            t.primary_key(&mut k);
        }
        let _ = backend;
        t
    }
}

impl Registry {
    /// Give every model (and model-less join table) without an entity a
    /// [`TableEntity`], so it runs on any adapter.
    pub fn attach_tables(&mut self) {
        let key_type = |r: &Registry, model: &str, key: &str| {
            r.model(model)
                .and_then(|m| m.field(key))
                .map(|f| column_type(&f.data_type))
                .unwrap_or(ColumnType::Integer)
        };
        let mut joins = Vec::new();
        for m in self.models.values() {
            for a in m.associations.values() {
                let (Some(j), Some(other), Some(tk)) = (&a.join, &a.other_key, &a.target_key)
                else {
                    continue;
                };
                if j.entity.is_some() {
                    continue;
                }
                let e = TableEntity::join(
                    &j.table,
                    [
                        (&a.foreign_key, key_type(self, &a.source, &a.source_key)),
                        (other, key_type(self, &a.target, tk)),
                    ],
                    j.timestamps.as_ref(),
                )
                .with_schema(j.schema.clone());
                joins.push((m.name.clone(), a.name.clone(), e));
            }
        }
        for (model, assoc, e) in joins {
            if let Some(j) = self
                .models
                .get_mut(&model)
                .and_then(|m| m.associations.get_mut(&assoc))
                .and_then(|a| a.join.as_mut())
            {
                j.entity = Some(crate::entity::EntityHandle(std::sync::Arc::new(e)));
            }
        }
        for m in self.models.values_mut() {
            if m.entity.is_none() {
                m.entity = Some(crate::entity::EntityHandle(std::sync::Arc::new(
                    TableEntity::of(m),
                )));
            }
        }
    }
}
