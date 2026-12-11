//! CSV, GraphQL-free (ormize `src/csv`): the limits a model's uploads run
//! under, the writer an export uses, and the errors both report with a
//! stable `code`.

use serde_json::Value;

pub mod header;
pub mod read;
pub mod upload;

pub use read::{
    read_csv, read_csv_bytes, read_csv_reader, read_csv_with, CsvCells, CsvReadOptions, CsvRecord,
    CsvTable, RecordDelimiter,
};
pub use upload::{Columns, CsvOperation, CsvRequest, CsvRows, ImportFile, ImportPlan, RowArgs};

/// ormize `CsvLimits`, resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsvLimits {
    pub max_rows: usize,
    pub max_bytes: usize,
    /// Files in one multi-file import (instance-wide).
    pub max_files: usize,
    /// Fields in one record, the header included (`CSV_TOO_MANY_COLUMNS`).
    /// Instance-wide; `None`, the default, is no cap.
    pub max_columns: Option<usize>,
    /// Bytes in one cell once unquoted (`CSV_CELL_TOO_LONG`). Instance-wide;
    /// `None`, the default, is no cap.
    pub max_cell_bytes: Option<usize>,
}

impl Default for CsvLimits {
    fn default() -> Self {
        CsvLimits {
            max_rows: 1000,
            max_bytes: 5 * 1024 * 1024,
            max_files: 10,
            max_columns: None,
            max_cell_bytes: None,
        }
    }
}

/// ormize `resolveCsvLimits`: the instance's switch and the definition's own
/// (`false` opts a model out; an object overrides the limits). `None`: no CSV.
pub fn resolve_limits(
    instance: Option<&CsvLimits>,
    definition: Option<&Value>,
) -> Option<CsvLimits> {
    let base = instance?;
    match definition {
        Some(Value::Bool(false)) => None,
        Some(Value::Object(o)) => Some(CsvLimits {
            max_rows: o
                .get("maxRows")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(base.max_rows),
            max_bytes: o
                .get("maxBytes")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(base.max_bytes),
            ..*base
        }),
        _ => Some(*base),
    }
}

/// A CSV failure (ormize `CsvUploadError`).
///
/// `code` and `message` are what gqlize reports; `row`, `column`, `file`,
/// `cause_code` and [`CsvError::detail`] let a caller write its own message.
/// `row` is only set where gqlize sets it (it is on the wire);
/// [`CsvError::data_row`] also finds the row of a parse or limit error.
#[derive(Debug, Clone, PartialEq)]
pub struct CsvError {
    pub code: &'static str,
    pub message: String,
    /// 1-based, the header excluded (a `u32` keeps the error small; rows
    /// are capped by the limits anyway).
    pub row: Option<u32>,
    pub column: Option<String>,
    /// Which file of a multi-file import.
    pub file: Option<String>,
    /// The code of the error that failed a row's write, if it had one.
    pub cause_code: Option<String>,
    /// The counts behind a read or limit error (boxed, so the error stays
    /// small); see [`CsvError::detail`].
    pub counts: Option<Box<CsvDetail>>,
}

/// The counts behind a read or limit error, each set where it applies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CsvDetail {
    /// The data row (1-based, the header excluded) the error is in, even
    /// where [`CsvError::row`] is left unset.
    pub record: Option<u32>,
    /// The 1-based line of the input (csv-parse's count): `CSV_PARSE`,
    /// `CSV_TOO_MANY_COLUMNS`, `CSV_CELL_TOO_LONG`.
    pub line: Option<u32>,
    /// The fields of the record: a `CSV_PARSE` record of the wrong length,
    /// `CSV_TOO_MANY_COLUMNS`.
    pub fields: Option<u32>,
    /// The fields of the header, for a `CSV_PARSE` record of the wrong
    /// length.
    pub header_fields: Option<u32>,
    /// The limit went past: `CSV_TOO_LARGE` (bytes), `CSV_TOO_MANY_ROWS`,
    /// `CSV_TOO_MANY_FILES`, `CSV_TOO_MANY_COLUMNS`, `CSV_CELL_TOO_LONG`
    /// (bytes).
    pub limit: Option<usize>,
}

impl CsvError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        CsvError {
            code,
            message: message.into(),
            row: None,
            column: None,
            file: None,
            cause_code: None,
            counts: None,
        }
    }

    /// The counts behind the error (all `None` when it has none).
    pub fn detail(&self) -> CsvDetail {
        self.counts.as_deref().copied().unwrap_or_default()
    }

    pub fn detail_mut(&mut self) -> &mut CsvDetail {
        self.counts.get_or_insert_with(Default::default)
    }

    /// The data row the error is about: `row`, else the detail's `record`.
    pub fn data_row(&self) -> Option<u32> {
        self.row.or(self.detail().record)
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.detail_mut().limit = Some(limit);
        self
    }

    pub fn in_record(mut self, record: usize) -> Self {
        self.detail_mut().record = Some(to_u32(record));
        self
    }

    pub fn on_line(mut self, line: usize) -> Self {
        self.detail_mut().line = Some(to_u32(line));
        self
    }

    /// An error that is not a CSV error at all (what csv-parse throws without
    /// a `CSV_` code): reported as a plain error, with no `code`.
    pub fn plain(message: impl Into<String>) -> Self {
        CsvError::new("", message)
    }

    pub fn is_plain(&self) -> bool {
        self.code.is_empty()
    }

    pub fn at(mut self, row: usize) -> Self {
        self.row = Some(to_u32(row));
        self
    }

    pub fn column(mut self, column: impl Into<String>) -> Self {
        self.column = Some(column.into());
        self
    }

    pub fn file(mut self, file: impl Into<String>) -> Self {
        self.file = Some(file.into());
        self
    }

    /// A row's write failed (`CSV_ROW_FAILED`), keeping the failure's code.
    pub fn row_failed(row: usize, e: &crate::OrmError) -> Self {
        let mut out = CsvError::new("CSV_ROW_FAILED", format!("Row {row}: {}", e.message)).at(row);
        out.cause_code = e
            .extensions
            .as_ref()
            .and_then(|x| x.get("code"))
            .and_then(|c| c.as_str())
            .map(str::to_string);
        out
    }
}

pub(crate) fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// How NULL is written (and read) by default.
pub const CSV_NULL: &str = "\\N";

/// How NULL is spelt in a CSV.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CsvNull {
    /// `\N` (ormize's). An empty cell reads as absent: the column is left
    /// out of the row.
    #[default]
    Marker,
    /// An empty cell, written and read. `\N` is then plain text.
    Empty,
}

impl CsvNull {
    fn text(self) -> &'static str {
        match self {
            CsvNull::Marker => CSV_NULL,
            CsvNull::Empty => "",
        }
    }
}

/// The line ending an export writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LineEnding {
    /// `\r\n` (RFC 4180, ormize's).
    #[default]
    CrLf,
    /// `\n`.
    Lf,
}

impl LineEnding {
    pub fn as_str(self) -> &'static str {
        match self {
            LineEnding::CrLf => "\r\n",
            LineEnding::Lf => "\n",
        }
    }
}

/// How [`write_csv_with`] writes. The default is [`write_csv`]'s output with
/// a header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvWriteOptions {
    /// One character other than a quote or a line break (default `,`).
    pub delimiter: Option<String>,
    /// Whether the column names come first (default `true`).
    pub header: bool,
    pub null: CsvNull,
    /// Prefix `'` to a cell (the header's too) that a spreadsheet would run
    /// as a formula: one starting with `=`, `+`, `-` or `@` after any
    /// leading whitespace, or with a tab or CR (OWASP CSV injection).
    /// Default `false`.
    pub formula_guard: bool,
    pub line_ending: LineEnding,
}

impl Default for CsvWriteOptions {
    fn default() -> Self {
        CsvWriteOptions {
            delimiter: None,
            header: true,
            null: CsvNull::Marker,
            formula_guard: false,
            line_ending: LineEnding::CrLf,
        }
    }
}

/// ormize `csvCellText`.
pub fn cell_text(v: Option<&Value>) -> String {
    cell_text_with(v, CsvNull::Marker)
}

/// [`cell_text`] with NULL spelt as `null` says.
pub fn cell_text_with(v: Option<&Value>, null: CsvNull) -> String {
    match v {
        None => String::new(),
        Some(Value::Null) => null.text().into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        // JS `String(number)`: integral values without a fraction
        Some(Value::Number(n)) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(f)) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i128),
            (None, Some(f)) => format!("{f}"),
            _ => n.to_string(),
        },
        Some(other) => other.to_string(),
    }
}

/// ormize `assertCsvDelimiter`.
pub fn check_delimiter(d: &str) -> Result<(), CsvError> {
    if d.chars().count() != 1 || d == "\"" || d == "\r" || d == "\n" {
        return Err(CsvError::new(
            "CSV_UNSUPPORTED",
            format!(
                "The delimiter must be one character other than a quote or a line break; got {}",
                serde_json::to_string(d).unwrap_or_default()
            ),
        ));
    }
    Ok(())
}

/// Whether a spreadsheet would read `text` as a formula.
pub fn is_formula(text: &str) -> bool {
    text.starts_with(['\t', '\r']) || text.trim_start().starts_with(['=', '+', '-', '@'])
}

/// `text` with `'` in front when it [`is_formula`].
pub fn guard_formula(text: &str) -> std::borrow::Cow<'_, str> {
    if is_formula(text) {
        format!("'{text}").into()
    } else {
        text.into()
    }
}

fn quote(text: &str, delimiter: &str) -> String {
    let needs = text.contains(delimiter) || text.contains(['"', '\r', '\n']) || text != text.trim();
    if needs {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// ormize `writeCsv`: RFC 4180 quoting, CRLF line ends, `\N` for NULL, an
/// empty cell for a value the row lacks.
pub fn write_csv(
    columns: &[String],
    rows: &[serde_json::Map<String, Value>],
    delimiter: Option<&str>,
    header: bool,
) -> Result<String, CsvError> {
    write_csv_with(
        columns,
        rows,
        &CsvWriteOptions {
            delimiter: delimiter.map(str::to_string),
            header,
            ..Default::default()
        },
    )
}

/// [`write_csv`] with the NULL spelling, formula guard and line ending
/// chosen.
pub fn write_csv_with(
    columns: &[String],
    rows: &[serde_json::Map<String, Value>],
    options: &CsvWriteOptions,
) -> Result<String, CsvError> {
    let d = options.delimiter.as_deref().unwrap_or(",");
    check_delimiter(d)?;
    let cell = |text: &str| {
        if options.formula_guard {
            quote(&guard_formula(text), d)
        } else {
            quote(text, d)
        }
    };
    let mut lines = Vec::new();
    if options.header {
        lines.push(columns.iter().map(|c| cell(c)).collect::<Vec<_>>().join(d));
    }
    for row in rows {
        lines.push(
            columns
                .iter()
                .map(|c| cell(&cell_text_with(row.get(c), options.null)))
                .collect::<Vec<_>>()
                .join(d),
        );
    }
    let end = options.line_ending.as_str();
    Ok(if lines.is_empty() {
        String::new()
    } else {
        format!("{}{end}", lines.join(end))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Map};

    #[test]
    fn writes_like_ormize() {
        let rows = vec![
            json!({"a": "x,y", "b": null, "c": 1.5})
                .as_object()
                .unwrap()
                .clone(),
            json!({"a": " pad", "b": "q\"t"})
                .as_object()
                .unwrap()
                .clone(),
        ];
        let cols: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            write_csv(&cols, &rows, None, true).unwrap(),
            "a,b,c\r\n\"x,y\",\\N,1.5\r\n\" pad\",\"q\"\"t\",\r\n"
        );
        assert!(write_csv(&cols, &rows, Some("ab"), true).is_err());
    }

    #[test]
    fn write_options() {
        let cols: Vec<String> = ["a", "b"].iter().map(|s| s.to_string()).collect();
        let row = |v: Value| v.as_object().unwrap().clone();
        let guard = CsvWriteOptions {
            formula_guard: true,
            ..Default::default()
        };
        type Rows = Vec<Map<String, Value>>;
        // (options, rows, expected)
        let cases: Vec<(CsvWriteOptions, Rows, &str)> = vec![
            // defaults: what write_csv writes
            (
                CsvWriteOptions::default(),
                vec![row(json!({"a": null, "b": "=1+1"}))],
                "a,b\r\n\\N,=1+1\r\n",
            ),
            (
                CsvWriteOptions {
                    null: CsvNull::Empty,
                    ..Default::default()
                },
                vec![row(json!({"a": null, "b": "\\N"}))],
                "a,b\r\n,\\N\r\n",
            ),
            (
                CsvWriteOptions {
                    line_ending: LineEnding::Lf,
                    ..Default::default()
                },
                vec![row(json!({"a": "x\ny", "b": 1}))],
                "a,b\n\"x\ny\",1\n",
            ),
            (
                CsvWriteOptions {
                    header: false,
                    delimiter: Some(";".into()),
                    line_ending: LineEnding::Lf,
                    ..Default::default()
                },
                vec![row(json!({"a": "x;y", "b": 1}))],
                "\"x;y\";1\n",
            ),
            (
                guard.clone(),
                vec![
                    row(json!({"a": "=SUM(A1)", "b": "+1"})),
                    row(json!({"a": "-2", "b": "@cmd"})),
                    row(json!({"a": "\tx", "b": "\rx"})),
                    row(json!({"a": "  =x", "b": "a=b"})),
                    row(json!({"a": -3, "b": "=\"q\",r"})),
                ],
                "a,b\r\n'=SUM(A1),'+1\r\n'-2,'@cmd\r\n'\tx,\"'\rx\"\r\n'  =x,a=b\r\n'-3,\"'=\"\"q\"\",r\"\r\n",
            ),
            // the header is guarded too; NULL never is
            (
                guard,
                vec![row(json!({"a": null}))],
                "a,b\r\n\\N,\r\n",
            ),
        ];
        for (i, (options, rows, expected)) in cases.into_iter().enumerate() {
            assert_eq!(
                write_csv_with(&cols, &rows, &options).unwrap(),
                expected,
                "case {i}"
            );
        }
        let headed: Vec<String> = vec!["=a".into()];
        assert_eq!(
            write_csv_with(
                &headed,
                &[],
                &CsvWriteOptions {
                    formula_guard: true,
                    ..Default::default()
                }
            )
            .unwrap(),
            "'=a\r\n"
        );
    }

    #[test]
    fn definition_limits_keep_the_instance_caps() {
        let base = CsvLimits {
            max_columns: Some(20),
            max_cell_bytes: Some(100),
            ..Default::default()
        };
        let got = resolve_limits(Some(&base), Some(&json!({"maxRows": 5}))).unwrap();
        assert_eq!(
            (got.max_rows, got.max_columns, got.max_cell_bytes),
            (5, Some(20), Some(100))
        );
        assert_eq!(resolve_limits(Some(&base), Some(&json!(false))), None);
    }
}
