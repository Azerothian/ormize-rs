//! CSV, GraphQL-free (ormize `src/csv`): the limits a model's uploads run
//! under, the writer an export uses, and the errors both report with a
//! stable `code`.

use serde_json::Value;

pub mod header;
pub mod read;
pub mod upload;

pub use read::{read_csv, CsvCells, CsvRecord, CsvTable};
pub use upload::{Columns, CsvOperation, CsvRequest, CsvRows, ImportFile, ImportPlan, RowArgs};

/// ormize `CsvLimits`, resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsvLimits {
    pub max_rows: usize,
    pub max_bytes: usize,
    /// Files in one multi-file import (instance-wide).
    pub max_files: usize,
}

impl Default for CsvLimits {
    fn default() -> Self {
        CsvLimits {
            max_rows: 1000,
            max_bytes: 5 * 1024 * 1024,
            max_files: 10,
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
            max_files: base.max_files,
        }),
        _ => Some(*base),
    }
}

/// A CSV failure (ormize `CsvUploadError`).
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
        }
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
        self.row = Some(u32::try_from(row).unwrap_or(u32::MAX));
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

/// How NULL is written (and read).
pub const CSV_NULL: &str = "\\N";

/// ormize `csvCellText`.
pub fn cell_text(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(Value::Null) => CSV_NULL.into(),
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
    let d = delimiter.unwrap_or(",");
    check_delimiter(d)?;
    let mut lines = Vec::new();
    if header {
        lines.push(
            columns
                .iter()
                .map(|c| quote(c, d))
                .collect::<Vec<_>>()
                .join(d),
        );
    }
    for row in rows {
        lines.push(
            columns
                .iter()
                .map(|c| quote(&cell_text(row.get(c)), d))
                .collect::<Vec<_>>()
                .join(d),
        );
    }
    Ok(if lines.is_empty() {
        String::new()
    } else {
        format!("{}\r\n", lines.join("\r\n"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
