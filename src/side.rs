//! Flattened 1:1 extension side tables (`docs/design/extension-side-tables.md`).
//!
//! A side table holds more fields of a model in a table of its own (often in
//! another schema, owned by another plugin), keyed 1:1 on the owner's
//! primary key:
//!
//! ```text
//! billing.invoice                    the owner's table
//! reports.billing__invoice__ext      side `reports` (id = billing.invoice.id)
//! crm.billing__invoice__ext          side `crm`
//! ```
//!
//! A record is **flat**: a side's fields are fields of the model named
//! `<side>.<field>` (`reports.category`), in [`Model::fields`] with their
//! column the side's own ([`Model::side_name`] says which side). Reads LEFT JOIN
//! the sides (a record without a side row reads its side fields as `null`);
//! writes insert / upsert the side rows of the fields they change, in the
//! same transaction; soft deletes and restores stamp the side rows that
//! share the owner's soft-delete columns; hard deletes remove them.
//!
//! Which sides a request includes is decided by its permission
//! ([`crate::permission::Permission::side`]) and, for a read, narrowed by
//! [`crate::read::ListQuery::sides`]. An excluded side is not read or
//! written, its fields are absent from rows, and naming one of its fields
//! in a filter, sort, cursor or input is refused ([`crate::SIDE_NOT_INCLUDED`]).
//!
//! Declare sides with `options.sides` in a [`crate::Definition`], or with
//! [`crate::ModelExtension::side_table`].

use indexmap::IndexMap;
use sea_query::{
    Alias, ColumnDef, Condition, Expr, ExprTrait, ForeignKey, ForeignKeyAction, OnConflict, Query,
    SelectStatement, SimpleExpr, TableCreateStatement,
};
use serde_json::{Map, Value};

use crate::adapter::{ColumnSpec, Db};
use crate::convert::{column_type, to_db_value};
use crate::definition::{DataType, FieldDefinition, SideDefinition};
use crate::model::{DefinitionError, FieldMeta, Model, Registry};
use crate::OrmError;

/// One side table of a model ([`Model::sides`]).
#[derive(Debug, Clone)]
pub struct SideTable {
    /// The prefix of its fields: `reports` in `reports.category`.
    pub name: String,
    /// The schema the side table lives in; `None` is unqualified.
    pub schema: Option<String>,
    pub table: String,
    /// The side's column holding the owner's key (empty until the registry
    /// resolves it: the owner's primary key column).
    pub key: String,
    /// Its fields, by their own name (`category`).
    pub fields: IndexMap<String, FieldMeta>,
    /// The side shares its owner's soft-delete columns (`deletedAt` and
    /// `options.softDelete`, under the owner's column names): stamped and
    /// cleared with the owner's.
    pub soft_delete: bool,
    /// A version column, raised with the owner's (`options.version`): it
    /// holds the owner's version as of the last write.
    pub version: Option<String>,
    /// The side table's own row-level security policies
    /// ([`crate::rls::ddl::generate_rls_sql`]).
    pub rls: Option<crate::rls::RlsOptions>,
    /// Set by the registry: the owner model.
    pub owner: String,
    /// Set by the registry: the owner's schema.
    pub owner_schema: Option<String>,
    /// Set by the registry: the owner's table.
    pub owner_table: String,
    /// Set by the registry: the owner's primary key column.
    pub owner_key: String,
    /// Set by the registry: the owner's primary key type (the side key's).
    pub key_type: DataType,
    /// Set by the registry: the owner's soft-delete fields the side shares
    /// (`deletedAt` first), when [`Self::soft_delete`].
    pub stamps: Vec<FieldMeta>,
}

impl SideTable {
    /// A side `name` stored in `table` (unqualified, keyed by the owner's
    /// primary key column name, no fields yet).
    pub fn new(name: impl Into<String>, table: impl Into<String>) -> Self {
        SideTable {
            name: name.into(),
            schema: None,
            table: table.into(),
            key: String::new(),
            fields: IndexMap::new(),
            soft_delete: false,
            version: None,
            rls: None,
            owner: String::new(),
            owner_schema: None,
            owner_table: String::new(),
            owner_key: String::new(),
            key_type: DataType::new("INTEGER"),
            stamps: Vec::new(),
        }
    }

    /// The side table's schema.
    pub fn schema(mut self, schema: impl Into<String>) -> Self {
        self.schema = Some(schema.into());
        self
    }

    /// The side's key column (default: the owner's primary key column).
    pub fn key(mut self, column: impl Into<String>) -> Self {
        self.key = column.into();
        self
    }

    /// A field of the side, declared as a definition field is.
    pub fn field(mut self, name: impl Into<String>, def: FieldDefinition) -> Self {
        let name = name.into();
        let meta = crate::model::field_meta(&name, &def);
        self.fields.insert(name, meta);
        self
    }

    /// A nullable field of type `data_type` in a column of its own name.
    pub fn column(self, name: impl Into<String>, data_type: DataType) -> Self {
        self.field(
            name,
            FieldDefinition {
                data_type,
                field: None,
                allow_null: None,
                default_value: None,
                primary_key: false,
                auto_increment: false,
                unique: None,
                description: None,
                comment: None,
                writable: None,
                deprecated: None,
            },
        )
    }

    /// The side shares its owner's soft-delete columns.
    pub fn soft_delete(mut self) -> Self {
        self.soft_delete = true;
        self
    }

    /// A version column raised with the owner's.
    pub fn version(mut self, column: impl Into<String>) -> Self {
        self.version = Some(column.into());
        self
    }

    /// Row-level security policies of the side table.
    pub fn rls(mut self, rls: crate::rls::RlsOptions) -> Self {
        self.rls = Some(rls);
        self
    }

    /// A side from its definition (`options.sides.<name>`).
    pub fn from_definition(name: &str, def: &SideDefinition) -> Self {
        let mut s = SideTable::new(name, def.table.clone());
        s.schema = def.schema.clone();
        s.key = def.key.clone().unwrap_or_default();
        for (f, d) in &def.define {
            s = s.field(f.clone(), d.clone());
        }
        s.soft_delete = def.soft_delete;
        s.version = def.version.clone();
        s.rls = def.rls.clone();
        s
    }

    /// The side table as statements name it.
    pub fn table_name(&self) -> sea_query::TableName {
        crate::table::table_name(self.schema.as_deref(), &self.table)
    }

    /// The flattened field name of the side's field `field`.
    pub fn flat(&self, field: &str) -> String {
        format!("{}.{field}", self.name)
    }

    /// A side column as a read of the joined side names it
    /// (`<side>.<column>`).
    pub fn alias_of(&self, column: &str) -> String {
        format!("{}.{column}", self.name)
    }

    /// `CREATE TABLE` for the side: its key (the owner's key type, primary
    /// key, a foreign key to the owner `ON DELETE CASCADE`), its fields, the
    /// shared soft-delete columns and the version column.
    pub fn create_table(&self) -> TableCreateStatement {
        let mut t = sea_query::Table::create();
        t.table(self.table_name()).if_not_exists();
        t.col(
            ColumnDef::new_with_type(Alias::new(&self.key), column_type(&self.key_type))
                .not_null()
                .primary_key(),
        );
        for f in self.fields.values() {
            let ty = column_type(&f.data_type);
            let mut d = ColumnDef::new_with_type(Alias::new(&f.column), ty.clone());
            if f.ddl_not_null {
                d.not_null();
            }
            if f.unique {
                d.unique_key();
            }
            if let Some(v) = f
                .default_value
                .as_ref()
                .and_then(|v| to_db_value(&ty, v).ok())
            {
                d.default(v);
            }
            t.col(&mut d);
        }
        for f in &self.stamps {
            t.col(ColumnDef::new_with_type(
                Alias::new(&f.column),
                column_type(&f.data_type),
            ));
        }
        if let Some(v) = &self.version {
            t.col(
                ColumnDef::new_with_type(Alias::new(v), sea_query::ColumnType::Integer)
                    .not_null()
                    .default(0),
            );
        }
        t.foreign_key(
            ForeignKey::create()
                .from(self.table_name(), Alias::new(&self.key))
                .to(
                    crate::table::table_name(self.owner_schema.as_deref(), &self.owner_table),
                    Alias::new(&self.owner_key),
                )
                .on_delete(ForeignKeyAction::Cascade),
        );
        t.to_owned()
    }

    /// How the side's columns are read and written.
    pub(crate) fn join(&self) -> SideJoin {
        SideJoin {
            name: self.name.clone(),
            table: self.table_name(),
            key: self.key.clone(),
            owner_key: self.owner_key.clone(),
            columns: self
                .fields
                .values()
                .map(|f| {
                    ColumnSpec::new(
                        f.column.clone(),
                        crate::geometry::decode_type(&column_type(&f.data_type)),
                    )
                })
                .collect(),
        }
    }

    fn key_type(&self) -> sea_query::ColumnType {
        column_type(&self.key_type)
    }

    fn key_value(&self, key: &Value) -> Result<sea_query::Value, OrmError> {
        to_db_value(&self.key_type(), key)
    }

    fn key_condition(&self, key: &Value) -> Result<Condition, OrmError> {
        Ok(Condition::all().add(Expr::col(Alias::new(&self.key)).eq(self.key_value(key)?)))
    }

    /// The column values of `values` (field-keyed by the side's own names,
    /// or by stamped owner fields' columns), typed for the side.
    fn typed(
        &self,
        values: &Map<String, Value>,
    ) -> Result<Vec<(Alias, sea_query::Value)>, OrmError> {
        let mut out = Vec::new();
        for (col, v) in values {
            let ty = self
                .fields
                .values()
                .find(|f| &f.column == col)
                .or_else(|| self.stamps.iter().find(|f| &f.column == col))
                .map(|f| column_type(&f.data_type))
                .or_else(|| {
                    (self.version.as_deref() == Some(col.as_str()))
                        .then_some(sea_query::ColumnType::Integer)
                })
                .ok_or_else(|| {
                    OrmError::msg(format!("side table {} has no column `{col}`", self.table))
                })?;
            out.push((Alias::new(col), to_db_value(&ty, v)?));
        }
        Ok(out)
    }

    /// `INSERT` the side row of `key` with column `values`.
    pub(crate) async fn insert(
        &self,
        db: Db<'_>,
        key: &Value,
        values: &Map<String, Value>,
    ) -> Result<(), OrmError> {
        let pairs = self.typed(values)?;
        let mut q = Query::insert();
        q.into_table(self.table_name());
        let mut cols = vec![Alias::new(&self.key)];
        let mut vals: Vec<SimpleExpr> = vec![self.key_value(key)?.into()];
        for (c, v) in pairs {
            cols.push(c);
            vals.push(v.into());
        }
        q.columns(cols);
        q.values(vals).map_err(|e| OrmError::msg(e.to_string()))?;
        db.execute(db.backend().build(&q)).await?;
        Ok(())
    }

    /// `INSERT ... ON CONFLICT (key) DO UPDATE` the side row of `key` with
    /// column `values` (MySQL: a locked look-up, then `UPDATE` or `INSERT`).
    pub(crate) async fn upsert(
        &self,
        db: Db<'_>,
        key: &Value,
        values: &Map<String, Value>,
    ) -> Result<(), OrmError> {
        if values.is_empty() {
            return Ok(());
        }
        if db.backend() == crate::adapter::Backend::MySql {
            // MySQL's `ON DUPLICATE KEY UPDATE` fires on any unique key, not
            // only the side's key: a value clashing with another record's
            // unique side field would update that record's row. So: the row
            // of `key`, locked, then an UPDATE or an INSERT (a clash fails as
            // a unique violation, as on the other databases).
            let mut q = Query::select();
            q.expr_as(Expr::cust("COUNT(*)"), Alias::new("n"))
                .from(self.table_name())
                .cond_where(self.key_condition(key)?)
                .lock_exclusive();
            let exists = crate::adapter::query_u64(db, db.backend().build(&q)).await? > 0;
            return if exists {
                self.update(db, key, values).await
            } else {
                self.insert(db, key, values).await
            };
        }
        let pairs = self.typed(values)?;
        let mut q = Query::insert();
        q.into_table(self.table_name());
        let mut cols = vec![Alias::new(&self.key)];
        let mut vals: Vec<SimpleExpr> = vec![self.key_value(key)?.into()];
        let mut update = Vec::new();
        for (c, v) in pairs {
            update.push(c.clone());
            cols.push(c);
            vals.push(v.into());
        }
        q.columns(cols);
        q.values(vals).map_err(|e| OrmError::msg(e.to_string()))?;
        q.on_conflict(
            OnConflict::column(Alias::new(&self.key))
                .update_columns(update)
                .to_owned(),
        );
        db.execute(db.backend().build(&q)).await?;
        Ok(())
    }

    /// `UPDATE` the side row of `key` (if there is one) with column `values`.
    pub(crate) async fn update(
        &self,
        db: Db<'_>,
        key: &Value,
        values: &Map<String, Value>,
    ) -> Result<(), OrmError> {
        if values.is_empty() {
            return Ok(());
        }
        let pairs = self.typed(values)?;
        let mut q = Query::update();
        q.table(self.table_name())
            .values(pairs.into_iter().map(|(c, v)| (c, SimpleExpr::from(v))))
            .cond_where(self.key_condition(key)?);
        db.execute(db.backend().build(&q)).await?;
        Ok(())
    }

    /// `DELETE` the side row of `key`.
    pub(crate) async fn delete(&self, db: Db<'_>, key: &Value) -> Result<(), OrmError> {
        let mut q = Query::delete();
        q.from_table(self.table_name())
            .cond_where(self.key_condition(key)?);
        db.execute(db.backend().build(&q)).await?;
        Ok(())
    }
}

/// A side as a read joins it: `LEFT JOIN (SELECT key AS "<side>.<key>",
/// col AS "<side>.<col>", ... FROM side) AS "<alias>" ON <alias>."<side>.<key>"
/// = <owner key>`. Its columns come out named `<side>.<column>`, so they
/// never clash with the owner's (bare) column names.
#[derive(Debug, Clone)]
pub struct SideJoin {
    pub name: String,
    pub table: sea_query::TableName,
    pub key: String,
    pub owner_key: String,
    /// The side's field columns, by their own names.
    pub columns: Vec<ColumnSpec>,
}

impl SideJoin {
    /// `<side>.<column>`.
    pub fn alias_of(&self, column: &str) -> String {
        format!("{}.{column}", self.name)
    }

    fn subquery(&self) -> SelectStatement {
        let mut s = Query::select();
        s.expr_as(
            Expr::col(Alias::new(&self.key)),
            Alias::new(self.alias_of(&self.key)),
        );
        for c in &self.columns {
            s.expr_as(
                Expr::col(Alias::new(&c.name)),
                Alias::new(self.alias_of(&c.name)),
            );
        }
        s.from(self.table.clone());
        s
    }

    /// LEFT JOIN the side under `alias`, on `owner_key` (the owner row's key
    /// column, as the statement names it).
    pub fn join(&self, select: &mut SelectStatement, alias: &str, owner_key: SimpleExpr) {
        select.join_subquery(
            sea_query::JoinType::LeftJoin,
            self.subquery(),
            Alias::new(alias),
            Condition::all().add(
                Expr::col((Alias::new(alias), Alias::new(self.alias_of(&self.key)))).eq(owner_key),
            ),
        );
    }

    /// The side's columns as a read decodes them (`<side>.<column>`).
    pub fn specs(&self) -> Vec<ColumnSpec> {
        self.columns
            .iter()
            .map(|c| ColumnSpec::new(self.alias_of(&c.name), c.ty.clone()))
            .collect()
    }
}

/// A side field's value correlated to its owner row, for a statement that
/// does not join the side: `(SELECT s.col FROM side s WHERE s.key = <owner
/// key>)`, `NULL` when the record has no side row (as the LEFT JOIN reads).
pub(crate) fn scalar(side: &SideTable, column: &str, alias: &str, owner_key: Expr) -> SimpleExpr {
    let sub = Query::select()
        .column((Alias::new(alias), Alias::new(column)))
        .from_as(side.table_name(), Alias::new(alias))
        .and_where(Expr::col((Alias::new(alias), Alias::new(&side.key))).eq(owner_key))
        .to_owned();
    SimpleExpr::SubQuery(
        None,
        Box::new(sea_query::SubQueryStatement::SelectStatement(sub)),
    )
}

// ----- the registry ----------------------------------------------------------

/// `SIDE_NOT_INCLUDED`: `field` of `side` on `model` was named, but the
/// request does not include the side.
pub fn not_included(model: &str, side: &str, field: &str) -> OrmError {
    let mut ext = Map::new();
    ext.insert("code".into(), Value::from(crate::SIDE_NOT_INCLUDED));
    ext.insert("model".into(), Value::from(model));
    ext.insert("side".into(), Value::from(side));
    ext.insert("field".into(), Value::from(field));
    OrmError::with_extensions(
        format!("`{model}.{field}` belongs to side `{side}`, which this request does not include."),
        ext,
    )
}

/// Add `side` to `m`: its fields become `m`'s (`<side>.<field>`), and the
/// side is resolved against its owner.
pub fn attach(m: &mut Model, mut side: SideTable) -> Result<(), DefinitionError> {
    let err = |why: String| {
        Err(DefinitionError(format!(
            "side `{}.{}`: {why}",
            m.name, side.name
        )))
    };
    if side.name.is_empty() || side.name.contains(['.', '?', '[', ']']) {
        return err("a side's name cannot be empty or contain `.`, `?`, `[` or `]`".into());
    }
    if m.sides.contains_key(&side.name) {
        return err("declared twice".into());
    }
    if m.fields.contains_key(&side.name) {
        return err("the name is a field of the model".into());
    }
    if m.associations.contains_key(&side.name)
        || m.definition
            .relationships
            .iter()
            .any(|r| r.name == side.name)
    {
        return err(
            "the name is a relationship of the model (a CSV header could not tell them apart)"
                .into(),
        );
    }
    if side.name == m.table {
        return err("the name is the owner's table name".into());
    }
    if m.primary_keys.len() != 1 {
        return err("side tables need a single-column primary key on the owner".into());
    }
    let pk = m
        .field(&m.primary_key)
        .cloned()
        .ok_or_else(|| DefinitionError(format!("`{}` has no primary key field", m.name)))?;
    if side.key.is_empty() {
        side.key = pk.column.clone();
    }
    side.owner = m.name.clone();
    side.owner_schema = m.schema.clone();
    side.owner_table = m.table.clone();
    side.owner_key = pk.column.clone();
    side.key_type = pk.data_type.clone();
    if side.soft_delete {
        if !m.soft_deletes() {
            return err("softDelete needs a paranoid owner".into());
        }
        side.stamps = std::iter::once("deletedAt")
            .chain(m.definition.options.soft_delete.keys().map(String::as_str))
            .filter_map(|f| m.field(f).cloned())
            .collect();
    } else {
        side.stamps.clear();
    }
    if side.version.is_some() && m.version.is_none() {
        return err("a version column needs a versioned owner (options.version)".into());
    }
    let mut reserved: Vec<&str> = vec![side.key.as_str()];
    reserved.extend(side.stamps.iter().map(|f| f.column.as_str()));
    reserved.extend(side.version.as_deref());
    for (name, f) in side.fields.iter_mut() {
        if name.contains(['.', '?', '[', ']']) {
            return err(format!(
                "field `{name}` cannot contain `.`, `?`, `[` or `]`"
            ));
        }
        if f.primary_key || f.auto_increment {
            return err(format!(
                "field `{name}` cannot be a primary key (the side is keyed by its owner)"
            ));
        }
        if f.data_type.name.eq_ignore_ascii_case("GEOMETRY") {
            return err(format!(
                "field `{name}` is a geometry column, which side tables do not hold"
            ));
        }
        if reserved.contains(&f.column.as_str()) {
            return err(format!(
                "field `{name}`'s column `{}` is the side's key, version or a soft-delete column",
                f.column
            ));
        }
        f.foreign_key = false;
        f.foreign_target = None;
    }
    for (name, f) in &side.fields {
        let flat = side.flat(name);
        if m.fields.contains_key(&flat) {
            return err(format!("field `{flat}` already exists"));
        }
        let mut meta = f.clone();
        meta.name = flat.clone();
        m.fields.insert(flat, meta);
    }
    m.sides.insert(side.name.clone(), side);
    Ok(())
}

/// The registry-wide checks: a side's name must not be a relationship's
/// (relationships an extension adds come after its sides).
pub fn validate(registry: &Registry) -> Result<(), DefinitionError> {
    for m in registry.models.values() {
        for s in m.sides.keys() {
            if m.associations.contains_key(s) {
                return Err(DefinitionError(format!(
                    "side `{}.{s}`: the name is a relationship of the model (a CSV header could not tell them apart)",
                    m.name
                )));
            }
        }
    }
    Ok(())
}

impl Model {
    /// The name of the side a field lives in, if any: `reports` for
    /// `reports.category` when side `reports` has a field `category` (a
    /// field's own name cannot contain `.`, so the last `.` splits it).
    pub fn side_name(&self, field: &str) -> Option<&str> {
        let (side, name) = field.rsplit_once('.')?;
        let side = self.sides.get(side)?;
        side.fields.contains_key(name).then_some(side.name.as_str())
    }

    /// The side a field lives in, if any.
    pub fn side_of(&self, field: &str) -> Option<&SideTable> {
        self.side_name(field).and_then(|s| self.sides.get(s))
    }

    /// A field's column as a statement over the model's table names it:
    /// the owner's `schema.table.column`, or a side field's
    /// `"<side>"."<side>.<column>"` (the side joined under its name, as a
    /// [`crate::table::TableEntity`] read joins it).
    pub fn column_ref(&self, field: &str) -> Option<sea_query::ColumnName> {
        let f = self.field(field)?;
        Some(match self.side_name(&f.name) {
            None => self.column_name(&f.column),
            Some(s) => (Alias::new(s), Alias::new(format!("{s}.{}", f.column))).into(),
        })
    }

    /// Every side's join, in declaration order.
    pub fn side_joins(&self) -> Vec<SideJoin> {
        self.sides.values().map(SideTable::join).collect()
    }

    /// The model's field values split by table: the owner's (field-keyed)
    /// and, per side, its column-keyed values.
    pub(crate) fn split_sides(
        &self,
        values: &Map<String, Value>,
    ) -> (Map<String, Value>, IndexMap<String, Map<String, Value>>) {
        let mut owner = Map::new();
        let mut sides: IndexMap<String, Map<String, Value>> = IndexMap::new();
        for (k, v) in values {
            match self.field(k) {
                Some(f) if self.side_name(&f.name).is_some() => {
                    sides
                        .entry(self.side_name(&f.name).expect("side").to_string())
                        .or_default()
                        .insert(f.column.clone(), v.clone());
                }
                _ => {
                    owner.insert(k.clone(), v.clone());
                }
            }
        }
        (owner, sides)
    }
}

// ----- per-request inclusion -------------------------------------------------

/// Which sides of which model a request includes.
pub trait Included {
    fn includes(&self, model: &Model, side: &str) -> bool;
}

impl<F: Fn(&Model, &str) -> bool> Included for F {
    fn includes(&self, model: &Model, side: &str) -> bool {
        self(model, side)
    }
}

/// Refuse a portable `where` on `model` that names a field of a side the
/// request does not include ([`not_included`]), through `and` / `or` /
/// `not`, an exposed method's `where: "column"` and relationship
/// quantifiers (against their target).
pub fn check_where(
    registry: &Registry,
    included: &dyn Included,
    model: &str,
    where_: &Value,
) -> Result<(), OrmError> {
    let Some(m) = registry.model(model) else {
        return Ok(());
    };
    let Value::Object(o) = where_ else {
        if let Value::Array(a) = where_ {
            for x in a {
                check_where(registry, included, model, x)?;
            }
        }
        return Ok(());
    };
    for (key, v) in o {
        if m.field(key).is_none() {
            match key.as_str() {
                "and" | "or" | "not" => {
                    check_where(registry, included, model, v)?;
                    continue;
                }
                _ => {}
            }
            if let Some(a) = m.associations.get(key) {
                if let Some((_, inner)) = crate::filter::parse_quantifier(v) {
                    check_where(registry, included, &a.target, &Value::Object(inner.clone()))?;
                }
                continue;
            }
            let declared = m
                .definition
                .expose
                .instance_methods
                .query
                .get(key)
                .and_then(|d| d.where_.as_ref());
            if let Some(Value::String(column)) = declared {
                check_field(m, included, column)?;
            } else if let Some(op) = m.methods.where_operators.get(key) {
                // a `where` operator stands for the filter it expands to
                check_where(registry, included, model, &op(v)?)?;
            }
            continue;
        }
        check_field(m, included, key)?;
    }
    Ok(())
}

/// Refuse `field` of `m` when it belongs to a side the request excludes.
pub fn check_field(m: &Model, included: &dyn Included, field: &str) -> Result<(), OrmError> {
    match m.side_name(field) {
        Some(s) if !included.includes(m, s) => Err(not_included(&m.name, s, field)),
        _ => Ok(()),
    }
}

/// Refuse an order on `m` that sorts by a field of an excluded side.
pub fn check_order(
    m: &Model,
    included: &dyn Included,
    order: &[(String, bool)],
) -> Result<(), OrmError> {
    for (field, _) in crate::read::expand_order(m, order) {
        check_field(m, included, &field)?;
    }
    Ok(())
}
