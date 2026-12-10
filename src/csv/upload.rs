//! CSV uploads, GraphQL-free (ormize `engine/csv.ts`, `engine/csv-import.ts`):
//! reading a file, splitting its columns into match keys and input, and
//! planning every row before the first write. A multi-file import adds
//! `@ref` labels, a write order and reference tokens.
//!
//! Typing a row's cells is the surface's half ([`CsvRows`]); writing the
//! planned rows in one transaction is the [`Writer`](crate::write::Writer)'s.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use super::header::{csv_list, is_ref_header, is_where_header, CSV_REF};
use super::read::{cell, read_csv, CsvCells, CsvRecord};
use super::{CsvError, CsvLimits};

/// What a CSV can carry. Restore and select stay JSON-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CsvOperation {
    Create,
    Update,
    Delete,
}

impl CsvOperation {
    pub fn name(self) -> &'static str {
        match self {
            CsvOperation::Create => "create",
            CsvOperation::Update => "update",
            CsvOperation::Delete => "delete",
        }
    }
}

/// A file's columns by role: `keys` find the rows to update or delete,
/// `input` is what is written.
#[derive(Debug, Clone, Default)]
pub struct Columns {
    pub keys: Vec<String>,
    pub input: Vec<String>,
}

/// One row's write: its `input` and / or `where`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RowArgs {
    pub input: Option<Value>,
    pub where_: Option<Value>,
}

/// The surface's half of an upload: refusing columns it will not take, and
/// converting a row's text cells into the typed arguments a JSON caller
/// would have sent.
pub trait CsvRows: Send + Sync {
    /// Refuse a column before any row is converted (`CSV_HEADER`).
    fn check_columns(&mut self, columns: &Columns) -> Result<(), CsvError>;
    /// A row's cells (split by role) as its write's arguments.
    fn to_args(&self, input: &CsvCells, keys: &CsvCells) -> Result<RowArgs, CsvError>;
    /// Imports: the model a `….@ref` column's labels must name.
    fn ref_target(&self, _column: &str) -> Option<String> {
        None
    }
}

/// One upload.
pub struct CsvRequest<'a> {
    pub upload: Value,
    /// Update / delete match columns (default: the primary key).
    pub keys: Option<Vec<String>>,
    pub delimiter: Option<String>,
    /// Instance-method transforms for every created / updated row.
    pub apply: Option<Map<String, Value>>,
    pub rows: Box<dyn CsvRows + 'a>,
}

/// ormize `atRow`: give a row-less error the row it came from.
pub fn at_row(e: CsvError, row: usize) -> CsvError {
    if e.row.is_some() {
        return e;
    }
    CsvError {
        message: format!("Row {row}: {}", e.message),
        ..e
    }
    .at(row)
}

/// Whether `apply` asks for any transform (a falsy value names one without
/// asking for it).
fn runs_transform(apply: Option<&Map<String, Value>>) -> bool {
    apply.is_some_and(|a| {
        a.values()
            .any(|v| !matches!(v, Value::Null | Value::Bool(false)))
    })
}

/// ormize `columnsFor`: split the header into key and input columns.
pub fn columns_for(
    model: &str,
    primary_keys: &[String],
    op: CsvOperation,
    header: &[String],
    requested: Option<&[String]>,
    apply: Option<&Map<String, Value>>,
) -> Result<Columns, CsvError> {
    let filters: Vec<&String> = header.iter().filter(|h| is_where_header(h)).collect();
    if op == CsvOperation::Create {
        if let Some(f) = filters.first() {
            return Err(CsvError::new(
                "CSV_HEADER",
                format!("A create matches no rows; \"{f}\" has nothing to filter"),
            )
            .column(f.as_str()));
        }
        return Ok(Columns {
            keys: vec![],
            input: header.to_vec(),
        });
    }
    let named = requested.unwrap_or_default();
    let keys: Vec<String> = if !named.is_empty() || !filters.is_empty() {
        named
            .iter()
            .filter(|k| !filters.contains(k))
            .cloned()
            .chain(filters.iter().map(|f| f.to_string()))
            .collect()
    } else {
        primary_keys.to_vec()
    };
    if keys.is_empty() {
        return Err(CsvError::new(
            "CSV_HEADER",
            format!("{model} has no primary key; name the columns to match rows on"),
        ));
    }
    for k in &keys {
        if !header.contains(k) {
            return Err(CsvError::new(
                "CSV_HEADER",
                format!("The CSV has no \"{k}\" column to match rows on"),
            )
            .column(k));
        }
    }
    let input: Vec<String> = header
        .iter()
        .filter(|c| !keys.contains(c))
        .cloned()
        .collect();
    if op == CsvOperation::Delete {
        if let Some(first) = input.first() {
            return Err(CsvError::new(
                "CSV_HEADER",
                format!(
                    "A delete takes only its key columns ({}); \"{first}\" is not one",
                    keys.join(", ")
                ),
            )
            .column(first));
        }
    }
    if op == CsvOperation::Update && input.is_empty() && !runs_transform(apply) {
        return Err(CsvError::new(
            "CSV_HEADER",
            "An update needs at least one column besides the key columns, or an `apply` transform",
        ));
    }
    Ok(Columns { keys, input })
}

fn pick(cells: &CsvCells, columns: &[String]) -> CsvCells {
    columns
        .iter()
        .filter_map(|c| cell(cells, c).map(|v| (c.clone(), v.map(str::to_string))))
        .collect()
}

/// ormize `planRow`.
pub fn plan_row(
    request: &CsvRequest<'_>,
    op: CsvOperation,
    columns: &Columns,
    row: usize,
    cells: &CsvCells,
) -> Result<RowArgs, CsvError> {
    let keys = pick(cells, &columns.keys);
    for k in &columns.keys {
        if !matches!(cell(&keys, k), Some(Some(_))) {
            return Err(CsvError::new(
                "CSV_ROW_INVALID",
                format!("Row {row}: the \"{k}\" key cell is empty"),
            )
            .at(row)
            .column(k));
        }
    }
    let args = request
        .rows
        .to_args(&pick(cells, &columns.input), &keys)
        .map_err(|e| at_row(e, row))?;
    if op != CsvOperation::Create
        && !matches!(&args.where_, Some(Value::Object(o)) if !o.is_empty())
    {
        return Err(CsvError::new(
            "CSV_ROW_INVALID",
            format!("Row {row}: its key columns produced no filter"),
        )
        .at(row));
    }
    Ok(args)
}

/// ormize `processCsv` up to the writes: read the file, check its columns and
/// convert every row. `limits` is `None` when the model takes no CSV.
pub fn plan(
    model: &str,
    limits: Option<CsvLimits>,
    primary_keys: &[String],
    op: CsvOperation,
    request: &mut CsvRequest<'_>,
) -> Result<Vec<(usize, RowArgs)>, CsvError> {
    let Some(limits) = limits else {
        return Err(CsvError::new(
            "CSV_UNSUPPORTED",
            format!("{model} does not accept CSV uploads"),
        ));
    };
    let table = read_csv(&request.upload, &limits, request.delimiter.as_deref())?;
    let columns = columns_for(
        model,
        primary_keys,
        op,
        &table.header,
        request.keys.as_deref(),
        request.apply.as_ref(),
    )?;
    request.rows.check_columns(&columns)?;
    table
        .records
        .iter()
        .map(|r| Ok((r.row, plan_row(request, op, &columns, r.row, &r.cells)?)))
        .collect()
}

// ----- multi-file imports -----------------------------------------------------------

/// One file of an import (create or update only).
pub struct ImportFile<'a> {
    /// How errors and results name it; unique within the import.
    pub name: String,
    pub model: String,
    pub op: CsvOperation,
    pub request: CsvRequest<'a>,
}

/// A planned row of an import file.
#[derive(Debug, Clone)]
pub struct PlannedRow {
    pub row: usize,
    pub args: RowArgs,
    pub label: Option<String>,
}

/// An import, read and converted: the files' write order, each file's rows,
/// and the token prefix its references carry until they are resolved.
#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub order: Vec<usize>,
    pub rows: Vec<Vec<PlannedRow>>,
    pub prefix: String,
}

/// Put the file's name on an error that has none yet (ormize `withFile`).
pub fn in_file(e: CsvError, name: &str) -> CsvError {
    if e.file.is_some() || e.is_plain() {
        return e;
    }
    CsvError {
        message: format!("{name}: {}", e.message),
        file: Some(name.to_string()),
        ..e
    }
}

fn invalid(message: String, row: usize, column: &str, file: &str) -> CsvError {
    CsvError::new("CSV_ROW_INVALID", message)
        .at(row)
        .column(column)
        .file(file)
}

struct Loaded {
    records: Vec<CsvRecord>,
    columns: Columns,
    labelled: bool,
    ref_columns: Vec<String>,
}

fn load(
    file: &mut ImportFile<'_>,
    limits: Option<CsvLimits>,
    primary_keys: &[String],
) -> Result<Loaded, CsvError> {
    let Some(limits) = limits else {
        return Err(CsvError::new(
            "CSV_UNSUPPORTED",
            format!("{} does not accept CSV uploads", file.model),
        ));
    };
    let table = read_csv(
        &file.request.upload,
        &limits,
        file.request.delimiter.as_deref(),
    )?;
    let body: Vec<String> = table
        .header
        .iter()
        .filter(|c| *c != CSV_REF)
        .cloned()
        .collect();
    let columns = columns_for(
        &file.model,
        primary_keys,
        file.op,
        &body,
        file.request.keys.as_deref(),
        file.request.apply.as_ref(),
    )?;
    let ref_columns: Vec<String> = body.iter().filter(|c| is_ref_header(c)).cloned().collect();
    for c in &ref_columns {
        if columns.keys.contains(c) {
            return Err(CsvError::new(
                "CSV_HEADER",
                format!("\"{c}\": a reference cannot be a match column"),
            )
            .column(c));
        }
    }
    file.request.rows.check_columns(&columns)?;
    Ok(Loaded {
        labelled: body.len() != table.header.len(),
        records: table.records,
        columns,
        ref_columns,
    })
}

/// The labels a reference cell names.
fn ref_labels(raw: &str) -> Result<Vec<String>, CsvError> {
    Ok(csv_list(raw)?
        .into_iter()
        .map(|l| match l {
            Value::String(s) => s.trim().to_string(),
            other => crate::csv::cell_text(Some(&other)).trim().to_string(),
        })
        .filter(|l| !l.is_empty())
        .collect())
}

fn token_prefix() -> String {
    format!("\u{0}csv-ref:{}:", uuid::Uuid::new_v4())
}

/// ormize `processCsvImport` up to the writes.
pub fn plan_import(
    files: &mut [ImportFile<'_>],
    max_files: Option<usize>,
    limits: impl Fn(&str) -> Option<CsvLimits>,
    primary_keys: impl Fn(&str) -> Vec<String>,
) -> Result<ImportPlan, CsvError> {
    let Some(max_files) = max_files else {
        return Err(CsvError::new(
            "CSV_UNSUPPORTED",
            "CSV uploads are not enabled",
        ));
    };
    if files.is_empty() {
        return Err(CsvError::new("CSV_UNSUPPORTED", "The import has no files"));
    }
    if files.len() > max_files {
        return Err(CsvError::new(
            "CSV_TOO_MANY_FILES",
            format!(
                "The import has {} files; the limit is {max_files}",
                files.len()
            ),
        )
        .with_limit(max_files));
    }
    let mut names = HashSet::new();
    for f in files.iter() {
        if !names.insert(f.name.clone()) {
            return Err(
                CsvError::new("CSV_HEADER", format!("Two files are named \"{}\"", f.name))
                    .file(&f.name),
            );
        }
    }
    let mut loaded = Vec::new();
    for f in files.iter_mut() {
        if !matches!(f.op, CsvOperation::Create | CsvOperation::Update) {
            return Err(in_file(
                CsvError::new(
                    "CSV_UNSUPPORTED",
                    format!(
                        "A multi-file import creates or updates; \"{}\" is neither",
                        f.op.name()
                    ),
                ),
                &f.name,
            ));
        }
        let pks = primary_keys(&f.model);
        let l = load(f, limits(&f.model), &pks).map_err(|e| in_file(e, &f.name))?;
        loaded.push(l);
    }

    // labels are unique across the import
    let mut owners: HashMap<String, (usize, usize)> = HashMap::new();
    for (i, l) in loaded.iter().enumerate() {
        if !l.labelled {
            continue;
        }
        for r in &l.records {
            let Some(Some(label)) = cell(&r.cells, CSV_REF) else {
                continue;
            };
            let label = label.trim();
            if label.is_empty() {
                continue;
            }
            if let Some((file, row)) = owners.get(label) {
                return Err(invalid(
                    format!(
                        "Row {}: the label \"{label}\" is already used by row {row} of \"{}\"",
                        r.row, files[*file].name
                    ),
                    r.row,
                    CSV_REF,
                    &files[i].name,
                ));
            }
            owners.insert(label.to_string(), (i, r.row));
        }
    }

    let mut depends: Vec<HashSet<usize>> = vec![HashSet::new(); loaded.len()];
    for (i, l) in loaded.iter().enumerate() {
        let name = &files[i].name;
        for r in &l.records {
            for column in &l.ref_columns {
                let Some(Some(raw)) = cell(&r.cells, column) else {
                    continue;
                };
                for label in ref_labels(raw).map_err(|e| in_file(e, name))? {
                    let Some(&(owner, owner_row)) = owners.get(&label) else {
                        return Err(invalid(
                            format!(
                                "Row {}: \"{column}\": no row is labelled \"{label}\"",
                                r.row
                            ),
                            r.row,
                            column,
                            name,
                        ));
                    };
                    let named = &files[owner].model;
                    if let Some(expected) = files[i].request.rows.ref_target(column) {
                        if &expected != named {
                            return Err(invalid(
                                format!(
                                    "Row {}: \"{column}\": \"{label}\" labels a {named} row, and this column takes a {expected}",
                                    r.row
                                ),
                                r.row,
                                column,
                                name,
                            ));
                        }
                    }
                    if owner != i {
                        depends[i].insert(owner);
                    } else if owner_row >= r.row {
                        return Err(invalid(
                            format!(
                                "Row {}: \"{column}\": \"{label}\" is row {owner_row} of the same file, which is not written before this one",
                                r.row
                            ),
                            r.row,
                            column,
                            name,
                        ));
                    }
                }
            }
        }
    }

    // referenced files first, the given order otherwise
    let mut order = Vec::new();
    let mut done = HashSet::new();
    while order.len() < loaded.len() {
        let next = (0..loaded.len())
            .find(|i| !done.contains(i) && depends[*i].iter().all(|d| done.contains(d)));
        let Some(next) = next else {
            let stuck: Vec<&str> = (0..loaded.len())
                .filter(|i| !done.contains(i))
                .map(|i| files[i].name.as_str())
                .collect();
            return Err(CsvError::new(
                "CSV_HEADER",
                format!(
                    "Files {} refer to each other in a cycle, so none can be written first",
                    stuck
                        .iter()
                        .map(|n| format!("\"{n}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
            .file(stuck[0]));
        };
        order.push(next);
        done.insert(next);
    }

    let prefix = token_prefix();
    let mut rows: Vec<Vec<PlannedRow>> = vec![Vec::new(); loaded.len()];
    for &i in &order {
        let l = &loaded[i];
        let file = &files[i];
        for r in &l.records {
            let mut swapped: CsvCells = Vec::new();
            for (c, v) in &r.cells {
                if c == CSV_REF {
                    continue;
                }
                let v = match v {
                    Some(raw) if l.ref_columns.contains(c) => Some(
                        ref_labels(raw)
                            .map_err(|e| in_file(e, &file.name))?
                            .iter()
                            .map(|label| format!("{prefix}{label}"))
                            .collect::<Vec<_>>()
                            .join("|"),
                    ),
                    other => other.clone(),
                };
                swapped.push((c.clone(), v));
            }
            let args = plan_row(&file.request, file.op, &l.columns, r.row, &swapped)
                .map_err(|e| in_file(e, &file.name))?;
            let label = if l.labelled {
                cell(&r.cells, CSV_REF)
                    .flatten()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            rows[i].push(PlannedRow {
                row: r.row,
                args,
                label,
            });
        }
    }
    Ok(ImportPlan {
        order,
        rows,
        prefix,
    })
}

/// ormize `resolveTokens`: every reference token swapped for the id of the
/// row it names.
pub fn resolve_tokens(
    value: &Value,
    prefix: &str,
    lookup: &dyn Fn(&str) -> Value,
) -> Result<Value, CsvError> {
    Ok(match value {
        Value::String(s) if s.contains(prefix) => {
            let label = s.strip_prefix(prefix).unwrap_or_default();
            if !s.starts_with(prefix) || label.contains(prefix) {
                return Err(CsvError::new(
                    "CSV_ROW_INVALID",
                    "That field takes one reference, not a list of them",
                ));
            }
            lookup(label)
        }
        Value::Array(a) => Value::Array(
            a.iter()
                .map(|v| resolve_tokens(v, prefix, lookup))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, v) in o {
                out.insert(k.clone(), resolve_tokens(v, prefix, lookup)?);
            }
            Value::Object(out)
        }
        other => other.clone(),
    })
}
