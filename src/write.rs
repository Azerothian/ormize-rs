//! The mutation engine: ormize's `processCreate` / `processUpdate` /
//! `processDelete` / `processRestore` / `processSelect` and relationship
//! mutations, through the database adapter. The rules are numbered as in gqlize-rs's
//! `docs/gqlize-spec/mutations.md`.

use sea_query::Condition;
use sea_query::{Alias, Expr, ExprTrait};

use crate::adapter::{Backend, Connection, Transaction};
use serde_json::{Map, Value};

use crate::csv::upload::{in_file, resolve_tokens};
use crate::csv::{CsvError, CsvOperation, ImportFile, ImportPlan, RowArgs};
use crate::definition::RelationshipKind;
use crate::entity::{Db, DynEntity, Find};
use crate::hook::{self, AfterWrite, BeforeWrite, WriteOp};
use crate::model::Event;
use crate::model::{Association, Model, Registry};
use crate::permission::{Scope, ScopeOperation};
use crate::read::{to_columns, to_fields, Deleted, ListQuery, Reader, Row};
use crate::scope::{self, merge_where, ScopeCx};
use crate::OrmError;

/// Translates a projection's keys (gqlize's global ids) at the points ormize
/// decodes them. The default leaves everything as it is.
pub trait KeyTranslator: Send + Sync {
    /// A `where` tree for `model` (nested filters too, against their target).
    fn where_(&self, _model: &str, tree: &Value) -> Result<Value, OrmError> {
        Ok(tree.clone())
    }
    /// The values of `model`'s primary and foreign keys in a create / update
    /// input (B4), decoded as gqlize's `translateId` leaves them (a decoded
    /// id is text, as in JS).
    fn input(
        &self,
        _model: &str,
        input: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OrmError> {
        Ok(input.clone())
    }
    /// Decoded keys typed for their columns (an integer key's text becomes a
    /// number), after the checks that compare them as JS would.
    fn normalize(
        &self,
        _model: &str,
        input: Map<String, Value>,
    ) -> Result<Map<String, Value>, OrmError> {
        Ok(input)
    }
}

/// No translation (raw keys).
pub struct RawKeys;
impl KeyTranslator for RawKeys {}

/// One `Mutation.models.<Model>(...)` call's arguments.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MutationArgs {
    /// The `apply` argument: instance-method transforms to run on each
    /// root created or updated row (§10.4). The only place the writer reads
    /// transforms from for a mutation.
    pub apply: Option<Map<String, Value>>,
    pub create: Vec<Value>,
    pub update: Vec<Value>,
    pub delete: Vec<Value>,
    pub restore: Vec<Value>,
    pub select: Vec<Value>,
}

/// The write side of the model layer.
pub struct Writer<'a> {
    pub registry: &'a Registry,
    pub backend: Backend,
    pub conn: &'a dyn Connection,
    pub keys: &'a dyn KeyTranslator,
    /// The request's row-level scope (`permission.scope`), if any.
    pub scope: Option<&'a ScopeCx>,
    /// The operation's arguments as the caller received them, handed to
    /// `before` / `after` and `override.<field>.input`. Never read for
    /// transforms: those come from [`MutationArgs::apply`] (or the `apply`
    /// given to [`Writer::write_csv`], [`Writer::create`], [`Writer::update`]).
    pub args: Value,
}

impl Writer<'_> {
    /// ormize `applyInstanceTransforms`: run the requested transforms in
    /// order. On a create they write the values; on an update they see the
    /// row and what they write joins the values.
    fn apply_transforms(
        &self,
        m: &Model,
        apply: Option<&Map<String, Value>>,
        mut values: Map<String, Value>,
        row: Option<&Row>,
    ) -> Result<Map<String, Value>, OrmError> {
        let Some(apply) = apply else {
            return Ok(values);
        };
        let mut target = match row {
            Some(r) => r.clone(),
            None => values.clone(),
        };
        let mut written = Map::new();
        for (name, value) in apply {
            if matches!(value, Value::Null | Value::Bool(false)) {
                continue;
            }
            let f = m.methods.transforms.get(name).ok_or_else(|| {
                OrmError::msg(format!(
                    "ormize: instance-method transform \"{}.{name}\" is exposed but the model declares no such instance method.",
                    m.name
                ))
            })?;
            let args = if value == &Value::Bool(true) {
                Value::Object(Map::new())
            } else {
                value.clone()
            };
            let result = f(crate::model::TransformCall {
                args,
                target: target.clone(),
                context: self.context(),
            })?;
            if let Value::Object(o) = result {
                for (k, v) in o {
                    target.insert(k.clone(), v.clone());
                    written.insert(k, v);
                }
            }
        }
        if row.is_none() {
            return Ok(target);
        }
        values.extend(written);
        Ok(values)
    }
}

/// The scope operation each nested relationship verb is (ormize `VERB_OPERATIONS`).
fn verb_operation(verb: &str) -> ScopeOperation {
    match verb {
        "create" => ScopeOperation::Create,
        "delete" => ScopeOperation::Delete,
        _ => ScopeOperation::Update,
    }
}

/// The current time as Sequelize stamps it (millisecond precision).
fn now() -> String {
    crate::dates::iso(crate::dates::now())
}

impl<'a> Writer<'a> {
    fn reader(&self) -> Reader<'a> {
        let mut r = Reader::new(self.registry, self.backend);
        // the rows a write reads and returns carry the sides the request
        // includes ([`crate::side`])
        r.side_gate = self.scope.and_then(|s| s.permission.clone());
        r
    }

    /// Whether the request includes side `side` of `m`
    /// ([`crate::permission::Permission::side`] on the scope's permission).
    fn side_included(&self, m: &Model, side: &str) -> bool {
        crate::permission::Gates(self.scope.and_then(|s| s.permission.as_deref()))
            .side(&m.name, side)
    }

    /// The sides of `m` the request includes.
    fn included_sides(&self, m: &Model) -> Vec<String> {
        m.sides
            .keys()
            .filter(|s| self.side_included(m, s))
            .cloned()
            .collect()
    }

    /// Write the side rows of the record `row` of `m` ([`crate::side`]):
    /// each side with values in `sides` (column-keyed), inserted on a
    /// create and upserted otherwise; a side's version column takes the
    /// owner's `version` (and is raised on a side row not otherwise
    /// written).
    async fn write_sides(
        &self,
        db: Db<'_>,
        m: &Model,
        row: &Row,
        sides: &indexmap::IndexMap<String, Map<String, Value>>,
        version: Option<&Value>,
        create: bool,
    ) -> Result<(), OrmError> {
        let key = row.get(&m.primary_key).cloned().unwrap_or(Value::Null);
        for (name, side) in &m.sides {
            let mut values = sides.get(name).cloned().unwrap_or_default();
            if let (Some(column), Some(v)) = (&side.version, version) {
                if values.is_empty() {
                    if !create {
                        let mut raise = Map::new();
                        raise.insert(column.clone(), v.clone());
                        side.update(db, &key, &raise).await?;
                    }
                    continue;
                }
                values.insert(column.clone(), v.clone());
            }
            if values.is_empty() {
                continue;
            }
            if create {
                side.insert(db, &key, &values).await?;
            } else {
                side.upsert(db, &key, &values).await?;
            }
        }
        Ok(())
    }

    /// Stamp (or clear) the soft-delete columns of the side rows of `row`
    /// that share them, with the owner's `values` (field-keyed).
    async fn stamp_sides(
        &self,
        db: Db<'_>,
        m: &Model,
        row: &Row,
        values: &Map<String, Value>,
    ) -> Result<(), OrmError> {
        let key = row.get(&m.primary_key).cloned().unwrap_or(Value::Null);
        let version = m.version.as_ref().and_then(|v| values.get(v));
        for side in m.sides.values().filter(|s| s.soft_delete) {
            let mut stamp = Map::new();
            for f in &side.stamps {
                if let Some(v) = values.get(&f.name) {
                    stamp.insert(f.column.clone(), v.clone());
                }
            }
            if let (Some(column), Some(v)) = (&side.version, version) {
                stamp.insert(column.clone(), v.clone());
            }
            side.update(db, &key, &stamp).await?;
        }
        Ok(())
    }

    fn model(&self, name: &str) -> Result<&'a Model, OrmError> {
        self.reader().model(name)
    }

    /// One entry's transaction: a savepoint inside the request's RLS
    /// transaction when there is one.
    async fn begin(&self) -> Result<Box<dyn Transaction>, OrmError> {
        match self.scope.and_then(|s| s.txn.as_ref()) {
            Some(t) => Ok(t.begin().await?),
            None => Ok(self.conn.begin().await?),
        }
    }

    fn context(&self) -> Value {
        self.scope.map(|s| s.context.clone()).unwrap_or(Value::Null)
    }

    /// `definition.before` on an input map.
    fn before_map(
        &self,
        m: &Model,
        event: Event,
        values: Map<String, Value>,
    ) -> Result<Map<String, Value>, OrmError> {
        if m.methods.before.is_none() {
            return Ok(values);
        }
        match m.before(event, Value::Object(values), &self.args, &self.context())? {
            Value::Object(o) => Ok(o),
            _ => Ok(Map::new()),
        }
    }

    /// Refuse a client filter naming a field or relationship the request's
    /// permission denies, when it asks for that
    /// ([`crate::permission::Permission::refuse_denied_fields`]). Checked
    /// before the scope is merged in: a scope may name what the client may
    /// not.
    fn check_client_where(&self, model: &str, w: Option<&Value>) -> Result<(), OrmError> {
        if let Some(w) = w.filter(|_| self.registry.models.values().any(|m| !m.sides.is_empty())) {
            let included = |m: &Model, s: &str| self.side_included(m, s);
            crate::side::check_where(self.registry, &included, model, w)?;
        }
        let Some(p) = self
            .scope
            .and_then(|s| s.permission.as_deref())
            .filter(|p| p.refuse_denied_fields())
        else {
            return Ok(());
        };
        match w {
            Some(w) => crate::permission::check_where(
                self.registry,
                crate::permission::Gates(Some(p)),
                model,
                w,
            ),
            None => Ok(()),
        }
    }

    fn scope_active(&self) -> bool {
        self.scope.is_some_and(|s| s.active())
    }

    /// `scopedWriteWhere` for a root write: `Ok(None)` when the scope denies
    /// it (after `scopeMiss`), else the merged filter.
    fn scoped_where(
        &self,
        model: &str,
        op: ScopeOperation,
        user: Option<Value>,
    ) -> Result<Option<Option<Value>>, OrmError> {
        let Some(sc) = self.scope.filter(|s| s.active()) else {
            return Ok(Some(user));
        };
        match sc.write_where(self.registry, model, op, user)? {
            Some(w) => Ok(Some(w)),
            None => {
                sc.miss(model, op)?;
                Ok(None)
            }
        }
    }

    /// `assertRowsInScope`: the rows a write produced must still be inside the
    /// read scope and the operation's scope, or the write is refused
    /// (`ScopeEscapeError`, rolling the entry back).
    async fn assert_in_scope(
        &self,
        db: Db<'_>,
        model: &str,
        op: ScopeOperation,
        rows: &[&Row],
    ) -> Result<(), OrmError> {
        let Some(sc) = self.scope.filter(|s| s.active()) else {
            return Ok(());
        };
        if rows.is_empty() {
            return Ok(());
        }
        let m = self.model(model)?;
        let ids: Vec<Value> = rows
            .iter()
            .map(|r| r.get(&m.primary_key).cloned().unwrap_or(Value::Null))
            .collect();
        let mut where_ = None;
        if op != ScopeOperation::Create {
            match sc.where_for(self.registry, model, ScopeOperation::Read)? {
                Err(()) => return Err(scope::escape(model, op)),
                Ok(w) => where_ = w,
            }
        }
        let own = match sc.where_for(self.registry, model, op)? {
            Err(()) => return Err(scope::escape(model, op)),
            Ok(w) => w,
        };
        let own = match (op, own) {
            (ScopeOperation::Create, Some(w)) => Some(scope::exclude_rows(
                self.registry,
                &w,
                model,
                model,
                &m.primary_key,
                &ids,
            )),
            (_, w) => w,
        };
        let Some(combined) = merge_where(where_, own.as_ref()) else {
            return Ok(());
        };
        let found = self
            .reader()
            .count(
                db,
                model,
                &ListQuery {
                    where_: Some(combined),
                    extra: Some(Self::pk_condition(m, rows)),
                    ..Default::default()
                },
            )
            .await?;
        if (found as usize) < ids.len() {
            return Err(scope::escape(model, op));
        }
        Ok(())
    }

    /// A2 / A3 / A5 / A6: run every argument in the fixed order, each entry
    /// in its own transaction; the first error stops the call.
    /// The cached reads a write on `models` may have changed are gone: each
    /// model's, and those of every model its relationship verbs reach.
    pub async fn invalidate_cache(&self, models: &[&str]) {
        if let Some(cache) = &self.registry.cache {
            let mut tags: Vec<String> = models
                .iter()
                .flat_map(|m| crate::cache::write_tags(self.registry, m))
                .collect();
            tags.sort();
            tags.dedup();
            cache.invalidate(&tags).await;
            // a write on the request's transaction: again once it commits
            if let Some(sc) = self.scope.filter(|s| s.txn.is_some()) {
                sc.after_commit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend(tags);
            }
        }
    }

    pub async fn mutate(&self, model: &str, args: &MutationArgs) -> Result<Vec<Row>, OrmError> {
        // a plugin takes over the models it claims, unless this request is
        // the one executing a handed-off write
        let direct = self.scope.is_some_and(|s| s.direct);
        if let Some(plugin) = self
            .registry
            .plugins
            .mutation
            .as_ref()
            .filter(|p| !direct && p.claims(model))
        {
            let call = crate::plugin::MutationCall {
                model: model.to_string(),
                args: args.clone(),
                context: self.context(),
            };
            let out = plugin.mutate(call).await;
            self.invalidate_cache(&[model]).await;
            return out;
        }
        let out = self.mutate_entries(model, args).await;
        self.invalidate_cache(&[model]).await;
        out
    }

    async fn mutate_entries(&self, model: &str, args: &MutationArgs) -> Result<Vec<Row>, OrmError> {
        let m = self.model(model)?;
        // gqlize `processAfter` on every row an entry returned, entry by entry
        let after = |rows: Vec<Row>, event: Event| -> Result<Vec<Row>, OrmError> {
            if m.methods.after.is_none() {
                return Ok(rows);
            }
            let mut out = Vec::new();
            for r in rows {
                if let Value::Object(o) =
                    m.after(event, Value::Object(r), &self.args, &self.context())?
                {
                    out.push(o);
                }
            }
            Ok(out)
        };
        let mut out = Vec::new();
        for input in &args.create {
            let txn = self.begin().await?;
            let r = self
                .create(txn.connection(), model, input, args.apply.as_ref())
                .await;
            match r {
                Ok(row) => {
                    txn.commit().await?;
                    // gqlize hands a create's `after` the entry's list of rows
                    let rows: Vec<Value> = row.into_iter().map(Value::Object).collect();
                    match m.methods.after.is_some() {
                        false => {
                            out.extend(rows.into_iter().filter_map(|r| r.as_object().cloned()))
                        }
                        true => match m.after(
                            Event::MutationCreate,
                            Value::Array(rows),
                            &self.args,
                            &self.context(),
                        )? {
                            Value::Array(a) => {
                                out.extend(a.into_iter().filter_map(|r| r.as_object().cloned()))
                            }
                            Value::Object(o) => out.push(o),
                            _ => {}
                        },
                    }
                }
                Err(e) => {
                    txn.rollback().await.ok();
                    return Err(e);
                }
            }
        }
        for (list, op) in [
            (&args.update, 0),
            (&args.delete, 1),
            (&args.restore, 2),
            (&args.select, 3),
        ] {
            for entry in list {
                let txn = self.begin().await?;
                let db = txn.connection();
                let r = match op {
                    0 => self.update(db, model, entry, args.apply.as_ref()).await,
                    1 | 2 => match versioned_entry(m, entry) {
                        Err(e) => Err(e),
                        Ok((where_, version)) if op == 1 => {
                            self.delete_at(db, model, where_, version).await
                        }
                        Ok((where_, version)) => self.restore_at(db, model, where_, version).await,
                    },
                    _ => self.select(db, model, entry).await,
                };
                match r {
                    Ok(rows) => {
                        txn.commit().await?;
                        let event = if op == 1 {
                            Event::MutationDelete
                        } else {
                            Event::MutationUpdate
                        };
                        out.extend(after(rows, event)?);
                    }
                    Err(e) => {
                        txn.rollback().await.ok();
                        return Err(e);
                    }
                }
            }
        }
        Ok(out)
    }

    // ----- CSV uploads ---------------------------------------------------------

    /// One planned CSV row's write.
    async fn csv_write(
        &self,
        db: Db<'_>,
        model: &str,
        op: CsvOperation,
        args: &RowArgs,
        apply: Option<&Map<String, Value>>,
    ) -> Result<Vec<Row>, OrmError> {
        let empty = Value::Object(Map::new());
        match op {
            CsvOperation::Create => Ok(self
                .create(db, model, args.input.as_ref().unwrap_or(&empty), apply)
                .await?
                .into_iter()
                .collect()),
            CsvOperation::Update => {
                let entry = serde_json::json!({
                    "input": args.input.clone().unwrap_or(empty.clone()),
                    "where": args.where_.clone().unwrap_or(empty),
                });
                self.update(db, model, &entry, apply).await
            }
            CsvOperation::Delete => {
                self.delete(db, model, Some(args.where_.as_ref().unwrap_or(&empty)))
                    .await
            }
        }
    }

    fn csv_event(op: CsvOperation) -> Event {
        match op {
            CsvOperation::Create => Event::MutationCreate,
            CsvOperation::Update => Event::MutationUpdate,
            CsvOperation::Delete => Event::MutationDelete,
        }
    }

    /// ormize `processCsv`'s writes: every planned row in one transaction, in
    /// file order; an update or delete row that matches nothing fails the
    /// upload (`CSV_ROW_NO_MATCH`). `apply` is the upload's transforms
    /// (`CsvRequest::apply`), run on every created / updated row. Each
    /// written row then gets `after`.
    pub async fn write_csv(
        &self,
        model: &str,
        op: CsvOperation,
        rows: &[(usize, RowArgs)],
        apply: Option<&Map<String, Value>>,
    ) -> Result<Vec<Row>, CsvError> {
        let plain = |e: OrmError| CsvError::plain(e.message);
        let direct = self.scope.is_some_and(|s| s.direct);
        if let Some(plugin) = self
            .registry
            .plugins
            .mutation
            .as_ref()
            .filter(|p| !direct && p.claims(model))
        {
            let call = crate::plugin::CsvCall {
                model: model.to_string(),
                op,
                rows: rows.to_vec(),
                apply: apply.cloned(),
                context: self.context(),
            };
            let out = plugin.csv(call).await.map_err(plain);
            self.invalidate_cache(&[model]).await;
            return out;
        }
        let m = self.model(model).map_err(plain)?;
        let txn = self.begin().await.map_err(plain)?;
        let mut written = Vec::new();
        for (row, args) in rows {
            let r = match self
                .csv_write(txn.connection(), model, op, args, apply)
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    txn.rollback().await.ok();
                    return Err(CsvError::row_failed(*row, &e));
                }
            };
            if op != CsvOperation::Create && r.is_empty() {
                txn.rollback().await.ok();
                return Err(CsvError::new(
                    "CSV_ROW_NO_MATCH",
                    format!("Row {row}: no {model} matched its key columns"),
                )
                .at(*row));
            }
            written.extend(r);
        }
        txn.commit().await.map_err(plain)?;
        self.invalidate_cache(&[model]).await;
        if m.methods.after.is_none() {
            return Ok(written);
        }
        let mut out = Vec::new();
        for r in written {
            if let Value::Object(o) = m
                .after(
                    Self::csv_event(op),
                    Value::Object(r),
                    &self.args,
                    &self.context(),
                )
                .map_err(plain)?
            {
                out.push(o);
            }
        }
        Ok(out)
    }

    /// ormize `processCsvImport`'s writes: the files in plan order, in one
    /// transaction, each reference token swapped for the id `ref_value`
    /// gives the row it names just before its row is written, each file with
    /// its own `apply` (`CsvRequest::apply`). What each file returned (its
    /// written rows through `after`, as `write_csv` returns them), and every
    /// labelled row as written.
    pub async fn write_import(
        &self,
        files: &[ImportFile<'_>],
        plan: &ImportPlan,
        ref_value: &(dyn Fn(&str, &Row) -> Value + Send + Sync),
    ) -> Result<(Vec<Vec<Row>>, Vec<(String, String, Row)>), CsvError> {
        let plain = |e: OrmError| CsvError::plain(e.message);
        let direct = self.scope.is_some_and(|s| s.direct);
        if let Some(plugin) = self.registry.plugins.mutation.as_ref().filter(|_| !direct) {
            for &i in &plan.order {
                let model = files[i].model.as_str();
                if plugin.claims(model) {
                    return Err(CsvError::plain(format!(
                        "a CSV import into {model} is not supported: its writes run elsewhere"
                    )));
                }
            }
        }
        let txn = self.begin().await.map_err(plain)?;
        let mut results: Vec<Vec<Row>> = vec![Vec::new(); files.len()];
        let mut refs: Vec<(String, String, Row)> = Vec::new();
        let mut ids: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
        for &i in &plan.order {
            let file = &files[i];
            let apply = file.request.apply.as_ref();
            for planned in &plan.rows[i] {
                let row = planned.row;
                let lookup = |label: &str| ids.get(label).cloned().unwrap_or(Value::Null);
                let step = async {
                    let resolve = |v: &Option<Value>| -> Result<Option<Value>, CsvError> {
                        v.as_ref()
                            .map(|v| resolve_tokens(v, &plan.prefix, &lookup))
                            .transpose()
                    };
                    let args = RowArgs {
                        input: resolve(&planned.args.input)
                            .map_err(|e| crate::csv::upload::at_row(e, row))?,
                        where_: resolve(&planned.args.where_)
                            .map_err(|e| crate::csv::upload::at_row(e, row))?,
                    };
                    let written = self
                        .csv_write(txn.connection(), &file.model, file.op, &args, apply)
                        .await
                        .map_err(|e| CsvError::row_failed(row, &e))?;
                    if file.op == CsvOperation::Update && written.is_empty() {
                        return Err(CsvError::new(
                            "CSV_ROW_NO_MATCH",
                            format!("Row {row}: no {} matched its key columns", file.model),
                        )
                        .at(row));
                    }
                    Ok(written)
                };
                let written = match step.await {
                    Ok(w) => w,
                    Err(e) => {
                        txn.rollback().await.ok();
                        return Err(in_file(e, &file.name));
                    }
                };
                if let Some(label) = &planned.label {
                    if written.len() != 1 {
                        txn.rollback().await.ok();
                        return Err(in_file(
                            CsvError::new(
                                "CSV_ROW_INVALID",
                                format!(
                                    "Row {row}: the label \"{label}\" would name {} rows",
                                    written.len()
                                ),
                            )
                            .at(row)
                            .column(crate::csv::header::CSV_REF),
                            &file.name,
                        ));
                    }
                    ids.insert(label.clone(), ref_value(&file.model, &written[0]));
                    refs.push((label.clone(), file.model.clone(), written[0].clone()));
                }
                results[i].extend(written);
            }
        }
        txn.commit().await.map_err(plain)?;
        let models: Vec<&str> = files.iter().map(|f| f.model.as_str()).collect();
        self.invalidate_cache(&models).await;
        // the same `after` a model field's CSV rows get, per model; what it
        // returns is the file's result (a non-object drops the row)
        for (i, file) in files.iter().enumerate() {
            let m = self.model(&file.model).map_err(plain)?;
            if m.methods.after.is_none() {
                continue;
            }
            let mut out = Vec::new();
            for r in std::mem::take(&mut results[i]) {
                if let Value::Object(o) = m
                    .after(
                        Self::csv_event(file.op),
                        Value::Object(r),
                        &self.args,
                        &self.context(),
                    )
                    .map_err(plain)?
                {
                    out.push(o);
                }
            }
            results[i] = out;
        }
        Ok((results, refs))
    }

    // ----- inputs ------------------------------------------------------------

    /// B1 `processInputs`: model fields in field order, present in the input
    /// and structurally writable.
    fn process_inputs(
        &self,
        m: &Model,
        input: &Map<String, Value>,
    ) -> Result<Map<String, Value>, OrmError> {
        let mut out = Map::new();
        for (name, f) in &m.fields {
            let Some(v) = input.get(name) else { continue };
            if let Some(side) = m.side_name(name) {
                if !self.side_included(m, side) {
                    return Err(crate::side::not_included(&m.name, side, name));
                }
            }
            // the version is ormize's to write (optimistic locking)
            if m.version.as_deref() == Some(name) {
                continue;
            }
            let writable = f.writable == Some(true) || !(f.primary_key || f.foreign_key);
            if writable {
                out.insert(name.clone(), v.clone());
            }
        }
        // `override.<field>.input`, for every override (given or not)
        for (name, f) in &m.methods.override_input {
            if let Some(v) = f(out.get(name), &self.args, &self.context())? {
                out.insert(name.clone(), v);
            }
        }
        Ok(out)
    }

    /// C7 validation: `notNull Violation: <Model>.<field> cannot be null`.
    fn validate_not_null(
        &self,
        m: &Model,
        values: &Map<String, Value>,
        creating: bool,
    ) -> Result<(), OrmError> {
        let mut errs = Vec::new();
        for f in m.fields.values() {
            if !f.ddl_not_null || f.auto_increment {
                continue;
            }
            if m.definition.options.timestamps
                && matches!(f.name.as_str(), "createdAt" | "updatedAt")
            {
                continue;
            }
            let violates = match values.get(&f.name) {
                Some(Value::Null) => true,
                Some(_) => false,
                // a side row is written only for the sides given values
                None => creating && !f.auto_populated && m.side_name(&f.name).is_none(),
            };
            if violates {
                errs.push(format!(
                    "notNull Violation: {}.{} cannot be null",
                    m.name, f.name
                ));
            }
        }
        if errs.is_empty() {
            Ok(())
        } else {
            Err(OrmError::msg(errs.join(",\n")))
        }
    }

    fn has_timestamps(m: &Model) -> bool {
        m.definition.options.timestamps && m.field("updatedAt").is_some()
    }

    fn pk_condition(m: &Model, rows: &[&Row]) -> Condition {
        if m.primary_keys.len() > 1 {
            // a composite key: (a = 1 AND b = 2) OR ...
            let mut any = Condition::any();
            for r in rows {
                let mut all = Condition::all();
                for k in &m.primary_keys {
                    let col = &m.field(k).expect("pk").column;
                    all = all.add(
                        Expr::col(Alias::new(col)).eq(json_expr(r.get(k).unwrap_or(&Value::Null))),
                    );
                }
                any = any.add(all);
            }
            if rows.is_empty() {
                return Condition::all().add(Expr::cust("0 = 1"));
            }
            return any;
        }
        let pk = &m.field(&m.primary_key).expect("pk").column;
        let vals: Vec<sea_query::SimpleExpr> = rows
            .iter()
            .map(|r| json_expr(r.get(&m.primary_key).unwrap_or(&Value::Null)))
            .collect();
        Condition::all().add(Expr::col(Alias::new(pk)).is_in(vals))
    }

    /// `UPDATE <m> SET <values> [, updatedAt = now] WHERE pk IN (rows)`:
    /// the number of rows the database says it changed. Fewer than asked
    /// means the database refused some (Postgres row-level security, a
    /// trigger) though ormize's own scope let them through. With write
    /// hooks, row by row ([`Self::update_one`]).
    async fn update_rows(
        &self,
        db: Db<'_>,
        m: &Model,
        rows: &[&Row],
        values: Map<String, Value>,
        op: WriteOp,
    ) -> Result<u64, OrmError> {
        if !Self::row_by_row(self.registry, m) {
            let condition = Self::pk_condition(m, rows);
            return self.update_rows_raw(db, m, rows, values, condition).await;
        }
        let mut n = 0;
        for row in rows {
            if self
                .update_one(db, m, row, values.clone(), op)
                .await?
                .is_some()
            {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Whether `m`'s writes go row by row: write hooks, or a version.
    fn row_by_row(registry: &Registry, m: &Model) -> bool {
        hook::any(registry, m) || m.version.is_some() || !m.sides.is_empty()
    }

    /// [`Self::update_rows`] as one statement over `condition` (the rows'
    /// keys), without hooks.
    async fn update_rows_raw(
        &self,
        db: Db<'_>,
        m: &Model,
        rows: &[&Row],
        mut values: Map<String, Value>,
        condition: Condition,
    ) -> Result<u64, OrmError> {
        if rows.is_empty() {
            return Ok(0);
        }
        if Self::has_timestamps(m) {
            values.insert("updatedAt".into(), Value::String(now()));
        }
        let mut cols = to_columns(m, &values);
        let (_, side_values) = m.split_sides(&values);
        if cols.is_empty() && side_values.values().any(|v| !v.is_empty()) && rows.len() == 1 {
            // only side fields change: the owner's row is still written (its
            // key set to itself), so the database decides whether the record
            // may be updated (row-level security, triggers) before any side
            // row is (a model with sides writes row by row: one row here)
            for k in &m.primary_keys {
                if let (Some(f), Some(v)) = (m.field(k), rows[0].get(k)) {
                    cols.insert(f.column.clone(), v.clone());
                }
            }
        }
        let n = if cols.is_empty() {
            // nothing to write: nothing was refused either
            rows.len() as u64
        } else {
            self.reader().entity(m)?.update(db, cols, condition).await?
        };
        if !m.sides.is_empty() && n > 0 {
            // the side rows, after the owner's (row by row: one row here)
            let (_, sides) = m.split_sides(&values);
            let version = m.version.as_ref().and_then(|v| values.get(v));
            for row in rows {
                self.write_sides(db, m, row, &sides, version, false).await?;
            }
        }
        Ok(n)
    }

    /// The row's key, and on a versioned model its version as read: the
    /// condition a write of `row` makes (optimistic locking), and the
    /// version it moves to.
    fn locked(m: &Model, row: &Row) -> (Condition, Option<(String, Value)>) {
        let mut condition = Self::pk_condition(m, &[row]);
        let Some(field) = m.version.as_ref() else {
            return (condition, None);
        };
        let column = m.field(field).map(|f| f.column.as_str()).unwrap_or(field);
        let at = row.get(field).cloned().unwrap_or(Value::Null);
        condition = condition.add(match &at {
            Value::Null => Expr::col(Alias::new(column)).is_null(),
            v => Expr::col(Alias::new(column)).eq(json_expr(v)),
        });
        let next = Value::from(version_of(&at).unwrap_or(0) + 1);
        (condition, Some((field.clone(), next)))
    }

    /// After a write of `row` changed nothing on a versioned model: the
    /// row moved on since it was read (stale), or the database refused it.
    async fn stale_or_refused(&self, db: Db<'_>, m: &Model, row: &Row) -> Result<(), OrmError> {
        let Some(field) = m.version.as_ref() else {
            return Ok(());
        };
        if let Some(now) = self.fetch_row(db, m, row).await? {
            let at = now.get(field).and_then(version_of);
            let read = row.get(field).and_then(version_of);
            if at != read {
                return Err(stale(m, row, at, read));
            }
        }
        Ok(())
    }

    /// One row's update, between the write hooks: the values written (the
    /// hooks may have changed them), or `None` when the database did not
    /// write the row. A row it did not write is reported as a row outside
    /// the scope is: left out.
    async fn update_one(
        &self,
        db: Db<'_>,
        m: &Model,
        row: &Row,
        mut values: Map<String, Value>,
        op: WriteOp,
    ) -> Result<Option<Map<String, Value>>, OrmError> {
        let hooked = hook::any(self.registry, m);
        let soft = op == WriteOp::Delete;
        if hooked {
            let context = self.context();
            let mut w = BeforeWrite {
                db,
                registry: self.registry,
                model: m,
                op,
                soft,
                context: &context,
                args: &self.args,
                current: Some(row),
                values: &mut values,
            };
            for h in hook::hooks_for(self.registry, m) {
                h.before_write(&mut w).await?;
            }
            values.retain(|k, _| m.field(k).is_some());
        }
        let (condition, next) = Self::locked(m, row);
        if let Some((field, next)) = next {
            values.insert(field, next);
        }
        if self
            .update_rows_raw(db, m, &[row], values.clone(), condition)
            .await?
            == 0
        {
            self.stale_or_refused(db, m, row).await?;
            return Ok(None);
        }
        if matches!(op, WriteOp::Delete | WriteOp::Restore) && !m.sides.is_empty() {
            self.stamp_sides(db, m, row, &values).await?;
        }
        if hooked {
            let after = self.fetch_row(db, m, row).await?;
            self.after_write(db, m, op, soft, Some(row), after.as_ref())
                .await?;
        }
        // a hook may have set a side the request excludes: written, but not
        // returned (an excluded side's fields are absent from rows)
        values.retain(|k, _| m.side_name(k).is_none_or(|s| self.side_included(m, s)));
        Ok(Some(values))
    }

    /// One row's `DELETE`, between the write hooks: whether the database
    /// deleted it.
    async fn delete_one(&self, db: Db<'_>, m: &Model, row: &Row) -> Result<bool, OrmError> {
        let hooked = hook::any(self.registry, m);
        if hooked {
            let context = self.context();
            let mut values = Map::new();
            let mut w = BeforeWrite {
                db,
                registry: self.registry,
                model: m,
                op: WriteOp::Delete,
                soft: false,
                context: &context,
                args: &self.args,
                current: Some(row),
                values: &mut values,
            };
            for h in hook::hooks_for(self.registry, m) {
                h.before_write(&mut w).await?;
            }
        }
        let (condition, _) = Self::locked(m, row);
        let deleted = self.reader().entity(m)?.delete(db, condition).await?;
        if deleted == 0 {
            self.stale_or_refused(db, m, row).await?;
            return Ok(false);
        }
        // the side rows go with it (the side DDL's foreign key cascades too)
        let key = row.get(&m.primary_key).cloned().unwrap_or(Value::Null);
        for side in m.sides.values() {
            side.delete(db, &key).await?;
        }
        if hooked {
            self.after_write(db, m, WriteOp::Delete, false, Some(row), None)
                .await?;
        }
        Ok(true)
    }

    /// What a soft delete writes: `deletedAt`, and the model's
    /// `options.softDelete` columns (`$now`: `now`; `$uuid`: `deletion`;
    /// `$context.<path>`: the request context's value there; else the value
    /// as given).
    fn soft_delete_values(&self, m: &Model, now: &str, deletion: &str) -> Map<String, Value> {
        let mut values = Map::new();
        values.insert("deletedAt".into(), Value::String(now.to_string()));
        let context = self.context();
        for (field, source) in &m.definition.options.soft_delete {
            let v = match source.as_str() {
                Some("$now") => Value::String(now.to_string()),
                Some("$uuid") => Value::String(deletion.to_string()),
                Some(s) if s.starts_with("$context.") => s["$context.".len()..]
                    .split('.')
                    .try_fold(&context, |v, k| v.get(k))
                    .cloned()
                    .unwrap_or(Value::Null),
                _ => source.clone(),
            };
            values.insert(field.clone(), v);
        }
        values
    }

    /// Run the after-write hooks.
    async fn after_write(
        &self,
        db: Db<'_>,
        m: &Model,
        op: WriteOp,
        soft: bool,
        before: Option<&Row>,
        after: Option<&Row>,
    ) -> Result<(), OrmError> {
        let context = self.context();
        let w = AfterWrite {
            db,
            registry: self.registry,
            model: m,
            op,
            soft,
            context: &context,
            args: &self.args,
            before,
            after,
        };
        for h in hook::hooks_for(self.registry, m) {
            h.after_write(&w).await?;
        }
        Ok(())
    }

    /// A row as the database holds it now (by its key, soft-deleted or not;
    /// no find hooks).
    async fn fetch_row(&self, db: Db<'_>, m: &Model, row: &Row) -> Result<Option<Row>, OrmError> {
        self.fetch_row_sides(db, m, row, None).await
    }

    /// [`Self::fetch_row`] with the sides `sides` (`None`: every side).
    async fn fetch_row_sides(
        &self,
        db: Db<'_>,
        m: &Model,
        row: &Row,
        sides: Option<Vec<String>>,
    ) -> Result<Option<Row>, OrmError> {
        let found = self
            .reader()
            .entity(m)?
            .find(
                db,
                Find {
                    condition: Self::pk_condition(m, &[row]),
                    limit: Some(1),
                    sides,
                    ..Default::default()
                },
            )
            .await?;
        Ok(found
            .into_iter()
            .next()
            .map(|r| to_fields(m, r, self.backend)))
    }

    // ----- create (C) ----------------------------------------------------------

    /// A root create of one input: `apply` names the transforms to run on it
    /// (§10.4), the scope's forced values are written and the created row is
    /// re-checked against the create scope.
    pub async fn create(
        &self,
        db: Db<'_>,
        model: &str,
        input: &Value,
        apply: Option<&Map<String, Value>>,
    ) -> Result<Option<Row>, OrmError> {
        let row = self.create_unchecked(db, model, input, apply, None).await?;
        if let Some(r) = &row {
            self.assert_in_scope(db, model, ScopeOperation::Create, &[r])
                .await?;
        }
        Ok(row)
    }

    /// A create without its scope re-check: a nested create under a parent
    /// can only satisfy a scope that follows its link once the link exists,
    /// so its caller checks after linking (ormize's create deferral).
    /// Transforms run only on a root create (nested creates pass `None`).
    ///
    /// `link` is the foreign key a nested hasMany / hasOne create points at
    /// its parent (`(field, parent's key)`): written with the row, so the
    /// not-null check, the hooks and the database (a `NOT NULL` column, a
    /// row-level security `WITH CHECK`) see the row as it is linked, not a
    /// row without its parent. It wins over a value the input or the scope
    /// gives, as the link that used to follow the insert did; the create's
    /// scope re-check still runs on the linked row.
    async fn create_unchecked(
        &self,
        db: Db<'_>,
        model: &str,
        input: &Value,
        apply: Option<&Map<String, Value>>,
        link: Option<(&str, Value)>,
    ) -> Result<Option<Row>, OrmError> {
        let m = self.model(model)?;
        let mut forced = None;
        if let Some(sc) = self.scope.filter(|s| s.active()) {
            match sc.resolve(self.registry, model, ScopeOperation::Create)? {
                Scope::Deny => {
                    sc.miss(model, ScopeOperation::Create)?;
                    return Ok(None);
                }
                Scope::Filter { set, .. } => forced = set,
                Scope::Unscoped => {}
            }
        }
        let raw = input.as_object().cloned().unwrap_or_default();
        let mut values = self.process_inputs(m, &raw)?;
        values = self.keys.input(model, &values)?;
        // the `set` half of a scope: values it forces (a client value that
        // disagrees is a forged request, refused). Compared as JS's `!==`
        // does, before keys are typed: a decoded id is text, so it never
        // equals a numeric forced key.
        let forced_check = forced.as_ref().map(|forced| {
            forced
                .iter()
                .any(|(k, v)| values.get(k).is_some_and(|x| !x.is_null() && x != v))
        });
        if forced_check == Some(true) {
            return Err(scope::denied(model, ScopeOperation::Create));
        }
        values = self.keys.normalize(model, values)?;
        if let Some(forced) = forced {
            for (k, v) in forced {
                values.insert(k, v);
            }
        }
        values = self.before_map(m, Event::MutationCreate, values)?;
        values = self.apply_transforms(m, apply, values, None)?;
        if values.is_empty() {
            // C6: nothing to insert, no nested writes
            return Ok(None);
        }
        if let Some((fk, key)) = link {
            values.insert(fk.to_string(), key);
        }
        if let Some(v) = &m.version {
            // Sequelize: a new row is at version 0
            values.insert(v.clone(), Value::from(0));
        }
        // a belongsTo `create` makes its target first, so this row is
        // written with the target's key (its foreign key may be NOT NULL)
        let raw_rest = self.create_targets_first(db, m, &raw, &mut values).await?;
        if Self::has_timestamps(m) {
            let n = now();
            let created_given = values
                .get("createdAt")
                .is_some_and(|v| !matches!(v, Value::Null) && v != "");
            if !created_given {
                values.insert("createdAt".into(), Value::String(n.clone()));
            }
            values.insert("updatedAt".into(), Value::String(n));
        }
        // Sequelize `save()`: validate (between the validate hooks), then
        // `beforeCreate` / `beforeSave`, insert, `afterCreate` / `afterSave`
        let hooked = !m.methods.hooks.is_empty();
        if hooked {
            let mut inst = Value::Object(values);
            m.run_hooks(&["beforeValidate"], &mut inst)?;
            values = inst.as_object().cloned().unwrap_or_default();
        }
        self.validate_not_null(m, &values, true)?;
        if hooked {
            let mut inst = Value::Object(values);
            m.run_hooks(&["afterValidate", "beforeCreate", "beforeSave"], &mut inst)?;
            values = inst
                .as_object()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|(k, _)| m.field(k).is_some())
                .collect();
        }
        let write_hooked = hook::any(self.registry, m);
        if write_hooked {
            let context = self.context();
            let mut w = BeforeWrite {
                db,
                registry: self.registry,
                model: m,
                op: WriteOp::Create,
                soft: false,
                context: &context,
                args: &self.args,
                current: None,
                values: &mut values,
            };
            for h in hook::hooks_for(self.registry, m) {
                h.before_write(&mut w).await?;
            }
            values.retain(|k, _| m.field(k).is_some());
        }
        let inserted = self
            .reader()
            .entity(m)?
            .insert(db, to_columns(m, &values))
            .await?;
        let mut row = to_fields(m, inserted, self.backend);
        if !m.sides.is_empty() {
            // then each side given values, with the owner's key; the row as
            // written, with the sides the request includes
            let (_, sides) = m.split_sides(&values);
            let version = m.version.as_ref().and_then(|v| values.get(v));
            self.write_sides(db, m, &row, &sides, version, true).await?;
            if write_hooked {
                if let Some(full) = self.fetch_row(db, m, &row).await? {
                    self.after_write(db, m, WriteOp::Create, false, None, Some(&full))
                        .await?;
                }
            }
            if let Some(r) = self
                .fetch_row_sides(db, m, &row, Some(self.included_sides(m)))
                .await?
            {
                row = r;
            }
        } else if write_hooked {
            self.after_write(db, m, WriteOp::Create, false, None, Some(&row))
                .await?;
        }
        if hooked {
            let mut inst = Value::Object(row);
            m.run_hooks(&["afterCreate", "afterSave"], &mut inst)?;
            row = inst.as_object().cloned().unwrap_or_default();
        }
        self.relationships(db, model, &mut row, &raw_rest).await?;
        Ok(Some(row))
    }

    /// A create's belongsTo `create` verbs, run before the row is written:
    /// each target is created (its own scope re-checked: it does not depend
    /// on this row) and its key goes into `values` (the last one wins, as
    /// linking them in turn did; none created leaves the key null). The
    /// input without those verbs is returned, for the rest of the nested
    /// writes after the insert.
    async fn create_targets_first(
        &self,
        db: Db<'_>,
        m: &Model,
        raw: &Map<String, Value>,
        values: &mut Map<String, Value>,
    ) -> Result<Map<String, Value>, OrmError> {
        let mut rest = raw.clone();
        for (name, assoc) in &m.associations {
            if assoc.kind != RelationshipKind::BelongsTo {
                continue;
            }
            let Some(rel) = raw.get(name).and_then(Value::as_object) else {
                continue;
            };
            let Some(v) = rel.get("create").filter(|v| is_truthy(v)) else {
                continue;
            };
            if let Some(Value::Object(r)) = rest.get_mut(name) {
                r.remove("create");
            }
            if self.verb_scope(&assoc.target, "create")?.is_none() {
                continue;
            }
            let t = self.model(&assoc.target)?;
            for item in as_list(v) {
                let item = match (&t.methods.before, item) {
                    (Some(_), Value::Object(o)) => {
                        Value::Object(self.before_map(t, Event::MutationCreate, o)?)
                    }
                    (_, other) => other,
                };
                let created =
                    Box::pin(self.create_unchecked(db, &assoc.target, &item, None, None)).await?;
                let key = match &created {
                    Some(c) => {
                        self.assert_in_scope(db, &assoc.target, ScopeOperation::Create, &[c])
                            .await?;
                        c.get(&assoc.source_key).cloned().unwrap_or(Value::Null)
                    }
                    None => Value::Null,
                };
                values.insert(assoc.foreign_key.clone(), key);
            }
        }
        Ok(rest)
    }

    // ----- update (D) ----------------------------------------------------------

    /// A root update of one `{input, where, limit}` entry; `apply` names the
    /// transforms to run on each matched row (§10.4).
    pub async fn update(
        &self,
        db: Db<'_>,
        model: &str,
        entry: &Value,
        apply: Option<&Map<String, Value>>,
    ) -> Result<Vec<Row>, OrmError> {
        let m = self.model(model)?;
        let input = entry
            .get("input")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let decoded = self.keys.input(model, &input)?;
        let decoded = self.keys.normalize(model, decoded)?;
        let decoded = self.before_map(m, Event::MutationUpdate, decoded)?;
        let where_ = match entry.get("where") {
            Some(w) if !matches!(w, Value::Null) => Some(self.keys.where_(model, w)?),
            _ => None,
        };
        self.check_client_where(model, where_.as_ref())?;
        let Some(where_) = self.scoped_where(model, ScopeOperation::Update, where_)? else {
            return Ok(Vec::new());
        };
        let limit = entry.get("limit").and_then(|l| l.as_u64());
        let expected = expected_version(m, entry.get("version"))?;
        let mut rows = self
            .reader()
            .list(
                db,
                model,
                &ListQuery {
                    where_,
                    limit,
                    ..Default::default()
                },
            )
            .await?;
        for row in &rows {
            check_version(m, row, expected)?;
        }
        let base_values = self.process_inputs(m, &decoded)?;
        let hooked = !m.methods.hooks.is_empty();
        // rows the database refused to write (row-level security): left out
        // of the answer, as rows outside the scope are
        let mut refused: Vec<usize> = Vec::new();
        for (i, row) in rows.iter_mut().enumerate() {
            let values = self.apply_transforms(m, apply, base_values.clone(), Some(row))?;
            if hooked && !values.is_empty() {
                // Sequelize `instance.update`: set, validate, `beforeUpdate` /
                // `beforeSave` (whose changes are written too), write when a
                // field changed, then `afterUpdate` / `afterSave`
                let mut inst = row.clone();
                inst.extend(values.clone());
                let mut inst = Value::Object(inst);
                m.run_hooks(&["beforeValidate"], &mut inst)?;
                let changed_now = changed_fields(m, row, &inst);
                self.validate_not_null(m, &changed_now, false)?;
                m.run_hooks(&["afterValidate", "beforeUpdate", "beforeSave"], &mut inst)?;
                let changed = changed_fields(m, row, &inst);
                if changed.is_empty() {
                    continue;
                }
                let snapshot = row.clone();
                let Some(written) = self
                    .update_one(db, m, &snapshot, changed, WriteOp::Update)
                    .await?
                else {
                    refused.push(i);
                    continue;
                };
                for (k, v) in written {
                    row.insert(k, v);
                }
                if Self::has_timestamps(m) {
                    if let Some(fresh) = self
                        .reader()
                        .by_pk(db, model, &snapshot[&m.primary_key])
                        .await?
                    {
                        row.insert("updatedAt".into(), fresh["updatedAt"].clone());
                    }
                }
                let mut inst = Value::Object(row.clone());
                m.run_hooks(&["afterUpdate", "afterSave"], &mut inst)?;
                *row = inst.as_object().cloned().unwrap_or_default();
                continue;
            }
            // D5: only changed fields are written
            let changed: Map<String, Value> = values
                .iter()
                .filter(|(k, v)| !same(row.get(*k), v, m, k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !changed.is_empty() {
                self.validate_not_null(m, &changed, false)?;
                let snapshot = row.clone();
                let Some(written) = self
                    .update_one(db, m, &snapshot, changed, WriteOp::Update)
                    .await?
                else {
                    refused.push(i);
                    continue;
                };
                for (k, v) in written {
                    row.insert(k, v);
                }
                if Self::has_timestamps(m) {
                    if let Some(fresh) = self
                        .reader()
                        .by_pk(db, model, &snapshot[&m.primary_key])
                        .await?
                    {
                        row.insert("updatedAt".into(), fresh["updatedAt"].clone());
                    }
                }
            }
        }
        let mut rows = keep_written(rows, &refused);
        for row in rows.iter_mut() {
            self.relationships(db, model, row, &input).await?;
        }
        let refs: Vec<&Row> = rows.iter().collect();
        self.assert_in_scope(db, model, ScopeOperation::Update, &refs)
            .await?;
        Ok(rows)
    }

    // ----- delete / restore / select (E) --------------------------------------

    pub async fn delete(
        &self,
        db: Db<'_>,
        model: &str,
        where_: Option<&Value>,
    ) -> Result<Vec<Row>, OrmError> {
        self.delete_at(db, model, where_, None).await
    }

    /// [`Self::delete`] of rows that must be at `version` (optimistic
    /// locking, `options.version`): a matched row at another version
    /// refuses the delete as [`crate::STALE`].
    pub async fn delete_at(
        &self,
        db: Db<'_>,
        model: &str,
        where_: Option<&Value>,
        version: Option<i64>,
    ) -> Result<Vec<Row>, OrmError> {
        let m = self.model(model)?;
        let where_ = match where_ {
            Some(w) if !matches!(w, Value::Null) => Some(self.keys.where_(model, w)?),
            _ => None,
        };
        self.check_client_where(model, where_.as_ref())?;
        let Some(where_) = self.scoped_where(model, ScopeOperation::Delete, where_)? else {
            return Ok(Vec::new());
        };
        let mut rows = self
            .reader()
            .list(
                db,
                model,
                &ListQuery {
                    where_,
                    ..Default::default()
                },
            )
            .await?;
        for row in &rows {
            check_version(m, row, version)?;
        }
        // one deletion id for every row this delete stamps (`$uuid`)
        let deletion = uuid::Uuid::new_v4().to_string();
        let mut refused: Vec<usize> = Vec::new();
        for (i, row) in rows.iter_mut().enumerate() {
            m.before(
                Event::MutationDelete,
                Value::Object(row.clone()),
                &self.args,
                &self.context(),
            )?;
            let mut inst = Value::Object(row.clone());
            m.run_hooks(&["beforeDestroy"], &mut inst)?;
            let snapshot = row.clone();
            if m.soft_deletes() {
                let n = now();
                let values = self.soft_delete_values(m, &n, &deletion);
                let Some(written) = self
                    .update_one(db, m, &snapshot, values, WriteOp::Delete)
                    .await?
                else {
                    refused.push(i);
                    continue;
                };
                for (k, v) in written {
                    row.insert(k, v);
                }
                if Self::has_timestamps(m) {
                    row.insert("updatedAt".into(), Value::String(n));
                }
            } else if !self.delete_one(db, m, &snapshot).await? {
                refused.push(i);
                continue;
            }
            let mut inst = Value::Object(row.clone());
            m.run_hooks(&["afterDestroy"], &mut inst)?;
            *row = inst.as_object().cloned().unwrap_or_default();
        }
        Ok(keep_written(rows, &refused))
    }

    pub async fn restore(
        &self,
        db: Db<'_>,
        model: &str,
        where_: Option<&Value>,
    ) -> Result<Vec<Row>, OrmError> {
        self.restore_at(db, model, where_, None).await
    }

    /// [`Self::restore`] of rows that must be at `version` (optimistic
    /// locking): a matched row at another version refuses it as
    /// [`crate::STALE`].
    pub async fn restore_at(
        &self,
        db: Db<'_>,
        model: &str,
        where_: Option<&Value>,
        version: Option<i64>,
    ) -> Result<Vec<Row>, OrmError> {
        let m = self.model(model)?;
        if !m.soft_deletes() {
            return Err(OrmError::msg(format!(
                "restore is not available for {model}: the model does not soft delete"
            )));
        }
        let where_ = match where_ {
            Some(w) if !matches!(w, Value::Null) => Some(self.keys.where_(model, w)?),
            _ => None,
        };
        self.check_client_where(model, where_.as_ref())?;
        let Some(where_) = self.scoped_where(model, ScopeOperation::Update, where_)? else {
            return Ok(Vec::new());
        };
        let mut rows = self
            .reader()
            .list(
                db,
                model,
                &ListQuery {
                    where_,
                    deleted: Deleted::Only,
                    ..Default::default()
                },
            )
            .await?;
        for row in &rows {
            check_version(m, row, version)?;
        }
        let mut refused: Vec<usize> = Vec::new();
        for (i, row) in rows.iter_mut().enumerate() {
            m.before(
                Event::MutationUpdate,
                Value::Object(row.clone()),
                &self.args,
                &self.context(),
            )?;
            let mut inst = Value::Object(row.clone());
            m.run_hooks(&["beforeRestore"], &mut inst)?;
            let snapshot = row.clone();
            let values = soft_delete_cleared(m);
            let Some(written) = self
                .update_one(db, m, &snapshot, values, WriteOp::Restore)
                .await?
            else {
                refused.push(i);
                continue;
            };
            for (k, v) in written {
                row.insert(k, v);
            }
            if Self::has_timestamps(m) {
                row.insert("updatedAt".into(), Value::String(now()));
            }
            let mut inst = Value::Object(row.clone());
            m.run_hooks(&["afterRestore"], &mut inst)?;
            *row = inst.as_object().cloned().unwrap_or_default();
        }
        let rows = keep_written(rows, &refused);
        let refs: Vec<&Row> = rows.iter().collect();
        self.assert_in_scope(db, model, ScopeOperation::Update, &refs)
            .await?;
        Ok(rows)
    }

    pub async fn select(
        &self,
        db: Db<'_>,
        model: &str,
        entry: &Value,
    ) -> Result<Vec<Row>, OrmError> {
        let where_ = match entry.get("where") {
            Some(w) if !matches!(w, Value::Null) => Some(self.keys.where_(model, w)?),
            _ => None,
        };
        self.check_client_where(model, where_.as_ref())?;
        let Some(where_) = self.scoped_where(model, ScopeOperation::Update, where_)? else {
            return Ok(Vec::new());
        };
        let limit = entry.get("limit").and_then(|l| l.as_u64());
        let mut rows = self
            .reader()
            .list(
                db,
                model,
                &ListQuery {
                    where_,
                    limit,
                    ..Default::default()
                },
            )
            .await?;
        let input = entry.get("input").and_then(|v| v.as_object()).cloned();
        if let Some(input) = input {
            for row in rows.iter_mut() {
                self.relationships(db, model, row, &input).await?;
            }
        }
        Ok(rows)
    }

    // ----- relationship mutations (F) ------------------------------------------

    /// F0: associations in registration order, verbs in a fixed order.
    pub async fn relationships(
        &self,
        db: Db<'_>,
        model: &str,
        row: &mut Row,
        input: &Map<String, Value>,
    ) -> Result<(), OrmError> {
        let m = self.model(model)?;
        for (name, assoc) in &m.associations {
            let Some(rel_input) = input.get(name) else {
                continue;
            };
            let Some(rel) = rel_input.as_object() else {
                continue;
            };
            let truthy = |k: &str| rel.get(k).is_some_and(is_truthy);
            let present = |k: &str| rel.get(k).is_some_and(|v| !matches!(v, Value::Null));
            for verb in [
                "create", "update", "delete", "remove", "add", "set", "restore", "select",
            ] {
                let wanted = match verb {
                    "create" | "update" | "delete" | "add" => truthy(verb),
                    _ => present(verb),
                };
                if !wanted {
                    continue;
                }
                // the target's scope for this verb, and (to reach an existing
                // row at all) its read scope
                let Some(sw) = self.verb_scope(&assoc.target, verb)? else {
                    continue;
                };
                let v = &rel[verb];
                match verb {
                    "create" => self.rel_create(db, m, assoc, row, v).await?,
                    "update" => self.rel_update(db, m, assoc, row, v, &sw).await?,
                    "delete" => self.rel_delete(db, m, assoc, row, v, input, &sw).await?,
                    "remove" => self.rel_remove(db, m, assoc, row, v, &sw).await?,
                    "add" => self.rel_add(db, m, assoc, row, v, &sw).await?,
                    "set" => self.rel_set(db, m, assoc, row, v, &sw).await?,
                    "restore" => self.rel_restore(db, m, assoc, row, v, &sw).await?,
                    _ => self.rel_select(db, m, assoc, row, v, &sw).await?,
                }
            }
        }
        Ok(())
    }

    /// A nested verb's scope filter on its target: `Ok(None)` when denied
    /// (after `scopeMiss`), `Ok(Some(None))` when unscoped.
    fn verb_scope(&self, target: &str, verb: &str) -> Result<Option<Option<Value>>, OrmError> {
        let Some(sc) = self.scope.filter(|s| s.active()) else {
            return Ok(Some(None));
        };
        let op = verb_operation(verb);
        let Ok(own) = sc.where_for(self.registry, target, op)? else {
            sc.miss(target, op)?;
            return Ok(None);
        };
        if op == ScopeOperation::Create {
            return Ok(Some(None));
        }
        let Ok(read) = sc.where_for(self.registry, target, ScopeOperation::Read)? else {
            sc.miss(target, op)?;
            return Ok(None);
        };
        Ok(Some(merge_where(read, own.as_ref())))
    }

    /// `assertLinkInScope`: after `add` / `set` re-point a key, the row whose
    /// key moved must still be inside its update scope.
    async fn assert_link(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &Row,
        targets: &[&Row],
    ) -> Result<(), OrmError> {
        if assoc.kind == RelationshipKind::BelongsTo {
            return self
                .assert_in_scope(db, &m.name, ScopeOperation::Update, &[row])
                .await;
        }
        self.assert_in_scope(db, &assoc.target, ScopeOperation::Update, targets)
            .await
    }

    // ----- belongsToMany links -------------------------------------------------

    /// The join table's entity, and the join model when it is registered.
    fn join_entity(
        &self,
        assoc: &Association,
    ) -> Result<(std::sync::Arc<dyn DynEntity>, Option<&'a Model>), OrmError> {
        if assoc.through_model {
            let jm = self.model(assoc.through.as_deref().unwrap_or_default())?;
            return Ok((self.reader().entity(jm)?, Some(jm)));
        }
        let j = assoc
            .join
            .as_ref()
            .ok_or_else(|| OrmError::msg(format!("`{}` has no join table", assoc.name)))?;
        let e = j
            .entity
            .as_ref()
            .ok_or_else(|| OrmError::msg(format!("join table `{}` has no entity", j.table)))?;
        Ok((e.0.clone(), None))
    }

    /// `fk = <row's key> [AND other IN (keys)]` on the join table.
    fn link_where(
        &self,
        assoc: &Association,
        row: &Row,
        keys: Option<&[Value]>,
    ) -> Result<Condition, OrmError> {
        let (_, fk, other) = assoc
            .join_columns(self.registry)
            .ok_or_else(|| OrmError::msg("no join table"))?;
        let src = row.get(&assoc.source_key).cloned().unwrap_or(Value::Null);
        let mut c = Condition::all().add(Expr::col(Alias::new(&fk)).eq(json_expr(&src)));
        if let Some(keys) = keys {
            c = c.add(
                Expr::col(Alias::new(&other)).is_in(keys.iter().map(json_expr).collect::<Vec<_>>()),
            );
        }
        Ok(c)
    }

    /// The target keys `row` is linked to.
    async fn linked_keys(
        &self,
        db: Db<'_>,
        assoc: &Association,
        row: &Row,
    ) -> Result<Vec<Value>, OrmError> {
        let (entity, _) = self.join_entity(assoc)?;
        let (_, _, other) = assoc.join_columns(self.registry).expect("join");
        let rows = entity
            .find(
                db,
                Find {
                    condition: self.link_where(assoc, row, None)?,
                    ..Default::default()
                },
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| r.get(&other).cloned())
            .collect())
    }

    /// Sequelize `addMultiple`: link every target not yet linked; with
    /// `through`, write those columns on the join row (new or existing).
    async fn add_links(
        &self,
        db: Db<'_>,
        assoc: &Association,
        row: &Row,
        targets: &[Row],
        through: Option<&Map<String, Value>>,
    ) -> Result<(), OrmError> {
        let (entity, join_model) = self.join_entity(assoc)?;
        let (_, fk, other) = assoc.join_columns(self.registry).expect("join");
        let t = self.model(&assoc.target)?;
        let tk = assoc
            .target_key
            .clone()
            .unwrap_or_else(|| t.primary_key.clone());
        let linked = self.linked_keys(db, assoc, row).await?;
        // `through` values in join columns (keys never)
        let through_cols: Map<String, Value> = match (through, join_model) {
            (Some(th), Some(jm)) => {
                let mut v = self.process_inputs(jm, th)?;
                v.remove(&assoc.foreign_key);
                if let Some(o) = &assoc.other_key {
                    v.remove(o);
                }
                to_columns(jm, &v)
            }
            _ => Map::new(),
        };
        let src = row.get(&assoc.source_key).cloned().unwrap_or(Value::Null);
        let mut seen: Vec<Value> = Vec::new();
        for target in targets {
            let key = target.get(&tk).cloned().unwrap_or(Value::Null);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            if linked.contains(&key) {
                if !through_cols.is_empty() {
                    entity
                        .update(
                            db,
                            through_cols.clone(),
                            self.link_where(assoc, row, Some(std::slice::from_ref(&key)))?,
                        )
                        .await?;
                }
                continue;
            }
            let mut cols = through_cols.clone();
            cols.insert(fk.clone(), src.clone());
            cols.insert(other.clone(), key);
            if let Some((created, updated)) = assoc.join.as_ref().and_then(|j| j.timestamps.clone())
            {
                let n = Value::String(now());
                cols.insert(created, n.clone());
                cols.insert(updated, n);
            }
            entity.insert(db, cols).await?;
        }
        Ok(())
    }

    /// Unlink `keys` (all links when `None`).
    async fn remove_links(
        &self,
        db: Db<'_>,
        assoc: &Association,
        row: &Row,
        keys: Option<&[Value]>,
    ) -> Result<(), OrmError> {
        if keys.is_some_and(|k| k.is_empty()) {
            return Ok(());
        }
        let (entity, _) = self.join_entity(assoc)?;
        entity
            .delete(db, self.link_where(assoc, row, keys)?)
            .await?;
        Ok(())
    }

    /// Split a `belongsToMany` link entry: through mode takes `{where, through}`.
    fn link_entry(assoc: &Association, entry: &Value) -> (Value, Option<Map<String, Value>>) {
        if assoc.is_btm() && assoc.through_model {
            if let Some(o) = entry.as_object() {
                if o.keys().all(|k| k == "where" || k == "through") {
                    return (
                        o.get("where").cloned().unwrap_or(Value::Null),
                        o.get("through").and_then(|t| t.as_object()).cloned(),
                    );
                }
            }
        }
        (entry.clone(), None)
    }

    fn target_keys(&self, assoc: &Association, rows: &[Row]) -> Result<Vec<Value>, OrmError> {
        let t = self.model(&assoc.target)?;
        let tk = assoc
            .target_key
            .clone()
            .unwrap_or_else(|| t.primary_key.clone());
        Ok(rows.iter().filter_map(|r| r.get(&tk).cloned()).collect())
    }

    fn singular(assoc: &Association) -> bool {
        matches!(
            assoc.kind,
            RelationshipKind::BelongsTo | RelationshipKind::HasOne
        )
    }

    /// The relationship getter: the target rows related to `row`, filtered.
    async fn related(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &Row,
        where_: Option<Value>,
        deleted: Deleted,
    ) -> Result<Vec<Row>, OrmError> {
        let Some(link) = self.reader().related_condition(m, &assoc.name, row)? else {
            return Ok(Vec::new());
        };
        let limit = if Self::singular(assoc) { Some(1) } else { None };
        self.reader()
            .list(
                db,
                &assoc.target,
                &ListQuery {
                    where_,
                    extra: Some(link),
                    limit,
                    deleted,
                    ..Default::default()
                },
            )
            .await
    }

    /// A nested verb's filter: the client's (decoded), then the scope.
    fn verb_where(
        &self,
        target: &str,
        w: Option<&Value>,
        sw: &Option<Value>,
    ) -> Result<Option<Value>, OrmError> {
        let user = match w {
            Some(w) => self.decode_where(target, w)?,
            None => None,
        };
        self.check_client_where(target, user.as_ref())?;
        Ok(merge_where(user, sw.as_ref()))
    }

    fn decode_where(&self, target: &str, w: &Value) -> Result<Option<Value>, OrmError> {
        if matches!(w, Value::Null) {
            Ok(None)
        } else {
            Ok(Some(self.keys.where_(target, w)?))
        }
    }

    /// Point `row` (the parent) at `target` through `assoc` (or unlink with `None`).
    async fn link_one(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &mut Row,
        target: Option<&Row>,
    ) -> Result<(), OrmError> {
        let t = self.model(&assoc.target)?;
        match assoc.kind {
            RelationshipKind::BelongsTo => {
                let new = target
                    .map(|r| r.get(&assoc.source_key).cloned().unwrap_or(Value::Null))
                    .unwrap_or(Value::Null);
                if row.get(&assoc.foreign_key) == Some(&new) {
                    return Ok(());
                }
                let mut values = Map::new();
                values.insert(assoc.foreign_key.clone(), new.clone());
                let snapshot = row.clone();
                // a parent the database would not write keeps its key
                if let Some(written) = self
                    .update_one(db, m, &snapshot, values, WriteOp::Update)
                    .await?
                {
                    row.extend(written);
                }
            }
            RelationshipKind::HasOne => {
                let key = row.get(&assoc.source_key).cloned().unwrap_or(Value::Null);
                let current = self
                    .related(db, m, assoc, row, None, Deleted::Exclude)
                    .await?;
                for old in &current {
                    if target.is_none_or(|n| n.get(&t.primary_key) != old.get(&t.primary_key)) {
                        let mut v = Map::new();
                        v.insert(assoc.foreign_key.clone(), Value::Null);
                        self.update_one(db, t, old, v, WriteOp::Update).await?;
                    }
                }
                if let Some(n) = target {
                    let mut v = Map::new();
                    v.insert(assoc.foreign_key.clone(), key);
                    self.update_one(db, t, n, v, WriteOp::Update).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether `child`'s foreign key already holds `row`'s key (hasMany /
    /// hasOne).
    fn points_at(assoc: &Association, row: &Row, child: &Row) -> bool {
        let key = row.get(&assoc.source_key).unwrap_or(&Value::Null);
        !key.is_null() && child.get(&assoc.foreign_key) == Some(key)
    }

    /// Set the foreign key of `children` to `row`'s key (hasMany add / link).
    async fn link_many(
        &self,
        db: Db<'_>,
        assoc: &Association,
        row: &Row,
        children: &[&Row],
    ) -> Result<(), OrmError> {
        let t = self.model(&assoc.target)?;
        let mut v = Map::new();
        v.insert(
            assoc.foreign_key.clone(),
            row.get(&assoc.source_key).cloned().unwrap_or(Value::Null),
        );
        self.update_rows(db, t, children, v, WriteOp::Update)
            .await?;
        Ok(())
    }

    async fn rel_create(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &mut Row,
        v: &Value,
    ) -> Result<(), OrmError> {
        let t = self.model(&assoc.target)?;
        for item in as_list(v) {
            // applyCreate runs the target's `before` on the raw entry too
            let item = match (&t.methods.before, item) {
                (Some(_), Value::Object(o)) => {
                    Value::Object(self.before_map(t, Event::MutationCreate, o)?)
                }
                (_, other) => other,
            };
            // a hasMany / hasOne child carries its parent's key from the
            // insert on (its foreign key may be NOT NULL)
            let link = matches!(
                assoc.kind,
                RelationshipKind::HasMany | RelationshipKind::HasOne
            )
            .then(|| {
                let key = row.get(&assoc.source_key).cloned().unwrap_or(Value::Null);
                (assoc.foreign_key.as_str(), key)
            });
            let created =
                Box::pin(self.create_unchecked(db, &assoc.target, &item, None, link)).await?;
            match assoc.kind {
                RelationshipKind::HasMany => {
                    // created linked; a hook that moved it is moved back
                    if let Some(c) = created.as_ref().filter(|c| !Self::points_at(assoc, row, c)) {
                        self.link_many(db, assoc, row, &[c]).await?;
                    }
                }
                RelationshipKind::BelongsToMany => {
                    if let Some(c) = &created {
                        self.add_links(db, assoc, row, std::slice::from_ref(c), None)
                            .await?;
                    }
                }
                _ => self.link_one(db, m, assoc, row, created.as_ref()).await?,
            }
            if let Some(c) = &created {
                // the create's re-check, now that the link exists
                let pk = &self.model(&assoc.target)?.primary_key;
                let fresh = self
                    .reader()
                    .by_pk(db, &assoc.target, &c[pk])
                    .await?
                    .unwrap_or_else(|| c.clone());
                self.assert_in_scope(db, &assoc.target, ScopeOperation::Create, &[&fresh])
                    .await?;
            }
        }
        Ok(())
    }

    async fn rel_update(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &Row,
        v: &Value,
        sw: &Option<Value>,
    ) -> Result<(), OrmError> {
        let t = self.model(&assoc.target)?;
        for entry in as_list(v) {
            let where_ = self.verb_where(&assoc.target, entry.get("where"), sw)?;
            let input = entry
                .get("input")
                .and_then(|i| i.as_object())
                .cloned()
                .unwrap_or_default();
            // F3: nested update does not decode ids in the input values;
            // the target's `before` gets the raw input and its answer is
            // written
            let values = if t.methods.before.is_some() {
                let i = self.before_map(t, Event::MutationUpdate, input.clone())?;
                self.process_inputs(t, &i)?
            } else {
                self.process_inputs(t, &input)?
            };
            let mut targets = self
                .related(db, m, assoc, row, where_, Deleted::Exclude)
                .await?;
            for target in targets.iter_mut() {
                let changed: Map<String, Value> = values
                    .iter()
                    .filter(|(k, val)| !same(target.get(*k), val, t, k))
                    .map(|(k, val)| (k.clone(), val.clone()))
                    .collect();
                if !changed.is_empty() {
                    let snapshot = target.clone();
                    let Some(written) = self
                        .update_one(db, t, &snapshot, changed, WriteOp::Update)
                        .await?
                    else {
                        // refused by the database: as if out of scope, so
                        // its nested verbs do not run either
                        continue;
                    };
                    for (k, val) in written {
                        target.insert(k, val);
                    }
                }
                Box::pin(self.relationships(db, &assoc.target, target, &input)).await?;
            }
        }
        Ok(())
    }

    // the verb's arguments plus the parent's input and the verb's scope
    #[allow(clippy::too_many_arguments)]
    async fn rel_delete(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &Row,
        v: &Value,
        parent_input: &Map<String, Value>,
        sw: &Option<Value>,
    ) -> Result<(), OrmError> {
        for f in as_list(v) {
            let where_ = self.verb_where(&assoc.target, Some(&f), sw)?;
            let mut targets = self
                .related(db, m, assoc, row, where_, Deleted::Exclude)
                .await?;
            if targets.is_empty() {
                continue;
            }
            for target in targets.iter_mut() {
                Box::pin(self.relationships(db, &assoc.target, target, parent_input)).await?;
            }
            // F4: a root delete of every target row matching `f`
            Box::pin(self.delete(db, &assoc.target, Some(&f))).await?;
        }
        Ok(())
    }

    async fn rel_remove(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &mut Row,
        v: &Value,
        sw: &Option<Value>,
    ) -> Result<(), OrmError> {
        if Self::singular(assoc) {
            // a to-one `remove` names no row: `true` unlinks whatever is
            // linked (belongsTo: the source's key; hasOne: the target's),
            // `false` does nothing; a filter is a collection's form
            return match v {
                Value::Bool(true) => self.link_one(db, m, assoc, row, None).await,
                Value::Bool(false) => Ok(()),
                _ => Err(OrmError::msg(format!(
                    "`remove` on {}.{} takes true or false: a {} relationship unlinks its one row",
                    m.name,
                    assoc.name,
                    assoc.kind.as_str()
                ))),
            };
        }
        let t = self.model(&assoc.target)?;
        for f in as_list(v) {
            let where_ = self.verb_where(&assoc.target, Some(&f), sw)?;
            let found = self
                .reader()
                .list(
                    db,
                    &assoc.target,
                    &ListQuery {
                        where_,
                        ..Default::default()
                    },
                )
                .await?;
            if assoc.is_btm() {
                let keys = self.target_keys(assoc, &found)?;
                self.remove_links(db, assoc, row, Some(&keys)).await?;
                continue;
            }
            let key = row.get(&assoc.source_key).cloned().unwrap_or(Value::Null);
            let linked: Vec<&Row> = found
                .iter()
                .filter(|r| r.get(&assoc.foreign_key) == Some(&key))
                .collect();
            let mut values = Map::new();
            values.insert(assoc.foreign_key.clone(), Value::Null);
            self.update_rows(db, t, &linked, values, WriteOp::Update)
                .await?;
        }
        Ok(())
    }

    async fn rel_add(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &Row,
        v: &Value,
        sw: &Option<Value>,
    ) -> Result<(), OrmError> {
        if Self::singular(assoc) {
            // gqlize offers `add` on collections only (a to-one relationship
            // has no `addMultiple` accessor); linking one row is `set`
            return Err(OrmError::msg(format!(
                "`add` is not available on {}.{}: a {} relationship takes `set` and `remove`",
                m.name,
                assoc.name,
                assoc.kind.as_str()
            )));
        }
        for entry in as_list(v) {
            let (f, through) = Self::link_entry(assoc, &entry);
            let where_ = self.verb_where(&assoc.target, Some(&f), sw)?;
            let found = self
                .reader()
                .list(
                    db,
                    &assoc.target,
                    &ListQuery {
                        where_,
                        ..Default::default()
                    },
                )
                .await?;
            if assoc.is_btm() {
                // a join row is the source's to write: nothing of the
                // target's moved (gqlize scopes it as the source's write)
                self.add_links(db, assoc, row, &found, through.as_ref())
                    .await?;
                continue;
            }
            let refs: Vec<&Row> = found.iter().collect();
            self.link_many(db, assoc, row, &refs).await?;
            let fresh = self.refetch(db, &assoc.target, &found).await?;
            let refs: Vec<&Row> = fresh.iter().collect();
            self.assert_link(db, m, assoc, row, &refs).await?;
        }
        Ok(())
    }

    async fn rel_set(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &mut Row,
        v: &Value,
        sw: &Option<Value>,
    ) -> Result<(), OrmError> {
        let t = self.model(&assoc.target)?;
        if Self::singular(assoc) {
            let where_ = self.verb_where(&assoc.target, Some(v), sw)?;
            let found = self
                .reader()
                .list(
                    db,
                    &assoc.target,
                    &ListQuery {
                        where_,
                        limit: Some(1),
                        ..Default::default()
                    },
                )
                .await?;
            self.link_one(db, m, assoc, row, found.first()).await?;
            let fresh = self.refetch(db, &assoc.target, &found).await?;
            let refs: Vec<&Row> = fresh.iter().collect();
            return self.assert_link(db, m, assoc, row, &refs).await;
        }
        let mut all: Vec<Row> = Vec::new();
        let mut entries: Vec<LinkRows> = Vec::new();
        for entry in as_list(v) {
            let (f, through) = Self::link_entry(assoc, &entry);
            let where_ = self.verb_where(&assoc.target, Some(&f), sw)?;
            let rows = self
                .reader()
                .list(
                    db,
                    &assoc.target,
                    &ListQuery {
                        where_,
                        ..Default::default()
                    },
                )
                .await?;
            all.extend(rows.iter().cloned());
            entries.push((rows, through));
        }
        if assoc.is_btm() {
            if entries.iter().any(|(_, t)| t.is_some()) {
                // with `through`: clear every link, then add entry by entry
                self.remove_links(db, assoc, row, None).await?;
                for (rows, through) in &entries {
                    self.add_links(db, assoc, row, rows, through.as_ref())
                        .await?;
                }
            } else {
                let keep = self.target_keys(assoc, &all)?;
                let linked = self.linked_keys(db, assoc, row).await?;
                let drop: Vec<Value> = linked.into_iter().filter(|k| !keep.contains(k)).collect();
                self.remove_links(db, assoc, row, Some(&drop)).await?;
                self.add_links(db, assoc, row, &all, None).await?;
            }
            return Ok(());
        }
        let current = self
            .related(db, m, assoc, row, None, Deleted::Exclude)
            .await?;
        let pk = &t.primary_key;
        let keep: Vec<&Value> = all.iter().filter_map(|r| r.get(pk)).collect();
        let drop: Vec<&Row> = current
            .iter()
            .filter(|r| r.get(pk).is_none_or(|k| !keep.contains(&k)))
            .collect();
        let mut values = Map::new();
        values.insert(assoc.foreign_key.clone(), Value::Null);
        self.update_rows(db, t, &drop, values, WriteOp::Update)
            .await?;
        let linked: Vec<&Value> = current.iter().filter_map(|r| r.get(pk)).collect();
        let add: Vec<&Row> = all
            .iter()
            .filter(|r| r.get(pk).is_none_or(|k| !linked.contains(&k)))
            .collect();
        self.link_many(db, assoc, row, &add).await?;
        let fresh = self.refetch(db, &assoc.target, &all).await?;
        let refs: Vec<&Row> = fresh.iter().collect();
        self.assert_link(db, m, assoc, row, &refs).await
    }

    /// Rows as they are now (after a link wrote their keys).
    async fn refetch(&self, db: Db<'_>, model: &str, rows: &[Row]) -> Result<Vec<Row>, OrmError> {
        if !self.scope_active() || rows.is_empty() {
            return Ok(rows.to_vec());
        }
        let m = self.model(model)?;
        let refs: Vec<&Row> = rows.iter().collect();
        self.reader()
            .list(
                db,
                model,
                &ListQuery {
                    extra: Some(Self::pk_condition(m, &refs)),
                    deleted: Deleted::Include,
                    ..Default::default()
                },
            )
            .await
    }

    async fn rel_restore(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &Row,
        v: &Value,
        sw: &Option<Value>,
    ) -> Result<(), OrmError> {
        let t = self.model(&assoc.target)?;
        for f in as_list(v) {
            let where_ = self.verb_where(&assoc.target, Some(&f), sw)?;
            let rows = self
                .related(db, m, assoc, row, where_, Deleted::Include)
                .await?;
            let deleted: Vec<&Row> = rows
                .iter()
                .filter(|r| r.get("deletedAt").is_some_and(is_truthy))
                .collect();
            let values = soft_delete_cleared(t);
            self.update_rows(db, t, &deleted, values, WriteOp::Restore)
                .await?;
        }
        Ok(())
    }

    async fn rel_select(
        &self,
        db: Db<'_>,
        m: &Model,
        assoc: &Association,
        row: &Row,
        v: &Value,
        sw: &Option<Value>,
    ) -> Result<(), OrmError> {
        for entry in as_list(v) {
            let where_ = self.verb_where(&assoc.target, entry.get("where"), sw)?;
            let input = entry
                .get("input")
                .and_then(|i| i.as_object())
                .cloned()
                .unwrap_or_default();
            let mut targets = self
                .related(db, m, assoc, row, where_, Deleted::Exclude)
                .await?;
            for target in targets.iter_mut() {
                Box::pin(self.relationships(db, &assoc.target, target, &input)).await?;
            }
        }
        Ok(())
    }
}

/// What a restore writes: `deletedAt` and every `options.softDelete`
/// column, cleared together.
fn soft_delete_cleared(m: &Model) -> Map<String, Value> {
    std::iter::once("deletedAt")
        .chain(m.definition.options.soft_delete.keys().map(String::as_str))
        .map(|f| (f.to_string(), Value::Null))
        .collect()
}

/// A version as a row holds it (a number; text from some drivers).
fn version_of(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// The version a caller names (an entry's `version`), on a versioned model.
fn expected_version(m: &Model, v: Option<&Value>) -> Result<Option<i64>, OrmError> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(_) if m.version.is_none() => Err(OrmError::msg(format!(
            "`{}` has no version: it takes no `version` (options.version)",
            m.name
        ))),
        Some(v) => version_of(v)
            .map(Some)
            .ok_or_else(|| OrmError::msg(format!("`version` must be an integer, not {v}"))),
    }
}

/// A delete / restore entry of a versioned model: its filter, or
/// `{where, version}` (the filter, and the version the rows must be at).
fn versioned_entry<'v>(
    m: &Model,
    entry: &'v Value,
) -> Result<(Option<&'v Value>, Option<i64>), OrmError> {
    if m.version.is_some() {
        if let Some(o) = entry.as_object() {
            if o.contains_key("version") && o.keys().all(|k| k == "where" || k == "version") {
                return Ok((o.get("where"), expected_version(m, o.get("version"))?));
            }
        }
    }
    Ok((Some(entry), None))
}

/// A row not at the version the caller named: stale.
fn check_version(m: &Model, row: &Row, expected: Option<i64>) -> Result<(), OrmError> {
    let (Some(field), Some(expected)) = (&m.version, expected) else {
        return Ok(());
    };
    let at = row.get(field).and_then(version_of);
    if at != Some(expected) {
        return Err(stale(m, row, at, Some(expected)));
    }
    Ok(())
}

/// [`crate::STALE`]: `row` of `m` is at version `at`, not `expected`.
fn stale(m: &Model, row: &Row, at: Option<i64>, expected: Option<i64>) -> OrmError {
    let key = row.get(&m.primary_key).cloned().unwrap_or(Value::Null);
    let shown = |v: Option<i64>| v.map_or("none".to_string(), |v| v.to_string());
    let mut ext = Map::new();
    ext.insert("code".into(), Value::from(crate::STALE));
    ext.insert("model".into(), Value::from(m.name.clone()));
    ext.insert("key".into(), key.clone());
    ext.insert("version".into(), at.map_or(Value::Null, Value::from));
    ext.insert("expected".into(), expected.map_or(Value::Null, Value::from));
    OrmError::with_extensions(
        format!(
            "stale: the {} row {} is at version {}, not {}",
            m.name,
            match &key {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            },
            shown(at),
            shown(expected)
        ),
        ext,
    )
}

/// `rows` without those at the `refused` positions (writes the database
/// did not make).
fn keep_written(rows: Vec<Row>, refused: &[usize]) -> Vec<Row> {
    if refused.is_empty() {
        return rows;
    }
    rows.into_iter()
        .enumerate()
        .filter(|(i, _)| !refused.contains(i))
        .map(|(_, r)| r)
        .collect()
}

/// The rows a link entry found, and its `through` values.
type LinkRows = (Vec<Row>, Option<Map<String, Value>>);

/// The model fields `inst` holds with values different from `row`'s.
fn changed_fields(m: &Model, row: &Row, inst: &Value) -> Map<String, Value> {
    inst.as_object()
        .into_iter()
        .flatten()
        .filter(|(k, v)| m.field(k).is_some() && !same(row.get(*k), v, m, k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn as_list(v: &Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a.clone(),
        Value::Null => Vec::new(),
        other => vec![other.clone()],
    }
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// Whether an input value equals what the row holds (Sequelize's `changed`).
fn same(current: Option<&Value>, new: &Value, m: &Model, field: &str) -> bool {
    let Some(cur) = current else { return false };
    if cur == new {
        return true;
    }
    match (cur, new) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Number(a), Value::String(b)) | (Value::String(b), Value::Number(a)) => {
            b.parse::<f64>().ok() == a.as_f64() && m.field(field).is_some()
        }
        _ => false,
    }
}

fn json_expr(v: &Value) -> sea_query::SimpleExpr {
    match v {
        Value::Number(n) => n
            .as_i64()
            .map(Expr::val)
            .unwrap_or_else(|| Expr::val(n.to_string())),
        Value::String(s) => Expr::val(s.clone()),
        Value::Bool(b) => Expr::val(*b),
        other => Expr::val(other.to_string()),
    }
}
