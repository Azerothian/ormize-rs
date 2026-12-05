//! Reading a CSV upload into a header and records (ormize `csv/source.ts`,
//! `csv/read.ts`), under the model's limits.
//!
//! The parser follows csv-parse as ormize configures it (`bom`, a one-byte
//! `delimiter`, `skip_empty_lines`, record delimiter discovered from the
//! first line end), down to its error messages and line numbers.

use serde_json::Value;

use super::{CsvError, CsvLimits, CSV_NULL};

/// One row's cells by header name, in header order. An empty cell is left
/// out; the `\N` cell is `None` (NULL).
pub type CsvCells = Vec<(String, Option<String>)>;

/// A cell of `cells`: `None` when absent, `Some(None)` when NULL.
pub fn cell<'a>(cells: &'a CsvCells, column: &str) -> Option<Option<&'a str>> {
    cells
        .iter()
        .find(|(c, _)| c == column)
        .map(|(_, v)| v.as_deref())
}

/// A data row and its 1-based position, the header not counted.
#[derive(Debug, Clone)]
pub struct CsvRecord {
    pub row: usize,
    pub cells: CsvCells,
}

#[derive(Debug, Clone)]
pub struct CsvTable {
    pub header: Vec<String>,
    pub records: Vec<CsvRecord>,
}

fn unreadable() -> CsvError {
    CsvError::new("CSV_UNSUPPORTED", "The upload is not a readable file")
}

/// ormize `csvChunks` over what a JSON variable can hold: CSV text, a list of
/// text chunks, or a carrier object (`{stream}` / `{promise}`, followed a few
/// levels deep).
/// An upload's bytes, in chunks: text (a string or list of strings), or
/// bytes that are not UTF-8 as `{"$base64": "..."}`, under graphql-upload's
/// `stream` / `promise` wrappers.
fn chunks(upload: &Value) -> Result<Vec<std::borrow::Cow<'_, [u8]>>, CsvError> {
    use std::borrow::Cow;
    fn chunk(v: &Value) -> Result<Cow<'_, [u8]>, CsvError> {
        match v {
            Value::String(s) => Ok(Cow::Borrowed(s.as_bytes())),
            Value::Object(o) => match o.get("$base64").and_then(|b| b.as_str()) {
                Some(b) => {
                    use base64::Engine;
                    base64::engine::general_purpose::STANDARD
                        .decode(b)
                        .map(Cow::Owned)
                        .map_err(|_| unreadable())
                }
                None => Err(unreadable()),
            },
            _ => Err(unreadable()),
        }
    }
    let mut value = upload;
    for _ in 0..4 {
        match value {
            Value::String(_) => return Ok(vec![chunk(value)?]),
            Value::Array(items) => return items.iter().map(chunk).collect(),
            Value::Object(o) => {
                if o.contains_key("$base64") {
                    return Ok(vec![chunk(value)?]);
                } else if let Some(s) = o.get("stream") {
                    value = s;
                } else if let Some(p) = o.get("promise") {
                    value = p;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    Err(unreadable())
}

/// ormize `checkDelimiter` (the read side's own wording and code).
fn check_delimiter(d: &str) -> Result<(), CsvError> {
    if d.encode_utf16().count() != 1 || d == "\"" || d == "\r" || d == "\n" {
        return Err(CsvError::new(
            "CSV_PARSE",
            format!(
                "Unsupported delimiter {}: use a single character other than a quote or a newline",
                serde_json::to_string(d).unwrap_or_default()
            ),
        ));
    }
    Ok(())
}

/// ormize `checkHeader`.
fn check_header(fields: Vec<String>) -> Result<Vec<String>, CsvError> {
    let header: Vec<String> = fields.into_iter().map(|n| n.trim().to_string()).collect();
    let mut seen = std::collections::HashSet::new();
    for (i, name) in header.iter().enumerate() {
        if name.is_empty() {
            return Err(CsvError::new(
                "CSV_HEADER",
                format!("Header column {} is blank", i + 1),
            ));
        }
        if !seen.insert(name.as_str()) {
            return Err(CsvError::new(
                "CSV_HEADER",
                format!("Header column \"{name}\" appears more than once"),
            )
            .column(name));
        }
    }
    Ok(header)
}

fn to_cells(header: &[String], fields: Vec<String>) -> CsvCells {
    let mut cells = Vec::new();
    for (name, raw) in header.iter().zip(fields) {
        if raw.is_empty() {
            continue;
        }
        let v = if raw == CSV_NULL { None } else { Some(raw) };
        cells.push((name.clone(), v));
    }
    cells
}

/// A csv-parse failure: `CSV_*` ones become `CSV_PARSE`, the one csv-parse
/// codes without the prefix (`INVALID_OPENING_QUOTE`) passes through as a
/// plain error. `late`: raised once the input ran out (csv-parse's flush),
/// after the records before it were read.
struct ParseFailure {
    error: CsvError,
    late: bool,
}

fn parse_error(code: &str, message: String, lines: usize, late: bool) -> ParseFailure {
    let error = if code.starts_with("CSV_") {
        let mut e = CsvError::new(
            "CSV_PARSE",
            format!("Malformed CSV (line {lines}): {message}"),
        );
        e.cause_code = Some(code.to_string());
        e
    } else {
        CsvError::plain(message)
    };
    ParseFailure { error, late }
}

/// csv-parse over the whole input: every record, and the error that stopped
/// it, if any.
fn parse(buf: &[u8], delimiter: &[u8]) -> (Vec<Vec<String>>, Option<ParseFailure>) {
    const CR: u8 = b'\r';
    const LF: u8 = b'\n';
    const QUOTE: u8 = b'"';
    let buf = buf.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(buf);
    let len = buf.len();
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field: Vec<u8> = Vec::new();
    let mut quoting = false;
    let mut was_quoting = false;
    let mut escaping = false;
    let mut was_row_delimiter = false;
    let mut lines = 1usize;
    let mut rd: Option<&'static [u8]> = None;
    let mut expected: Option<usize> = None;
    // csv-parse holds the last few bytes back for the flush pass
    let tail = |pos: usize, quoting: bool| -> bool {
        let left = len - pos - 1;
        let need = if quoting { 4 } else { 2 };
        left < need
    };
    let discover = |pos: usize| -> Option<&'static [u8]> {
        let candidates: [&'static [u8]; 3] = [b"\r\n", b"\n", b"\r"];
        candidates
            .into_iter()
            .find(|c| buf[pos.min(len)..].starts_with(c))
    };
    let is_rd = |rd: Option<&[u8]>, pos: usize| -> usize {
        match rd {
            Some(r) if buf[pos.min(len)..].starts_with(r) => r.len(),
            _ => 0,
        }
    };
    let on_field = |field: &mut Vec<u8>, record: &mut Vec<String>, was_quoting: &mut bool| {
        record.push(String::from_utf8_lossy(field).into_owned());
        field.clear();
        *was_quoting = false;
    };
    let mut on_record = |record: &mut Vec<String>,
                         records: &mut Vec<Vec<String>>,
                         lines: usize,
                         late: bool|
     -> Option<ParseFailure> {
        let n = record.len();
        let want = *expected.get_or_insert(n);
        if n != want {
            return Some(parse_error(
                "CSV_RECORD_INCONSISTENT_FIELDS_LENGTH",
                format!("Invalid Record Length: expect {want}, got {n} on line {lines}"),
                lines,
                late,
            ));
        }
        records.push(std::mem::take(record));
        None
    };
    let mut pos = 0;
    while pos < len {
        if was_row_delimiter {
            lines += 1;
            was_row_delimiter = false;
        }
        if !quoting && rd.is_none() {
            rd = discover(pos);
        }
        let chr = buf[pos];
        if chr == CR || chr == LF {
            was_row_delimiter = true;
        }
        if escaping {
            escaping = false;
        } else {
            if quoting && chr == QUOTE && pos + 1 < len && buf[pos + 1] == QUOTE {
                escaping = true;
                pos += 1;
                continue;
            }
            if chr == QUOTE {
                if quoting {
                    let next = buf.get(pos + 1);
                    let is_delim = buf[pos + 1..].starts_with(delimiter);
                    let is_record = if rd.is_none() {
                        rd = discover(pos + 1);
                        rd.is_some()
                    } else {
                        is_rd(rd, pos + 1) > 0
                    };
                    if next.is_none() || is_delim || is_record {
                        quoting = false;
                        was_quoting = true;
                        pos += 1;
                        continue;
                    }
                    let got = char::from(*next.unwrap_or(&0));
                    return (
                        records,
                        Some(parse_error(
                            "CSV_INVALID_CLOSING_QUOTE",
                            format!(
                                "Invalid Closing Quote: got \"{got}\" at line {lines} instead of delimiter, record delimiter, trimable character (if activated) or comment"
                            ),
                            lines,
                            tail(pos, quoting),
                        )),
                    );
                } else if !field.is_empty() {
                    let value = String::from_utf8_lossy(&field).into_owned();
                    return (
                        records,
                        Some(parse_error(
                            "INVALID_OPENING_QUOTE",
                            format!(
                                "Invalid Opening Quote: a quote is found on field {} at line {lines}, value is {}",
                                record.len(),
                                serde_json::to_string(&value).unwrap_or_default()
                            ),
                            lines,
                            tail(pos, quoting),
                        )),
                    );
                } else {
                    quoting = true;
                    pos += 1;
                    continue;
                }
            }
            if !quoting {
                let rdl = is_rd(rd, pos);
                if rdl > 0 {
                    let empty = !was_quoting && record.is_empty() && field.is_empty();
                    if !empty {
                        on_field(&mut field, &mut record, &mut was_quoting);
                        if let Some(e) =
                            on_record(&mut record, &mut records, lines, tail(pos, false))
                        {
                            return (records, Some(e));
                        }
                    }
                    pos += rdl;
                    continue;
                }
                if !delimiter.is_empty() && buf[pos..].starts_with(delimiter) {
                    on_field(&mut field, &mut record, &mut was_quoting);
                    pos += delimiter.len();
                    continue;
                }
            }
        }
        field.push(chr);
        pos += 1;
    }
    if quoting {
        return (
            records,
            Some(parse_error(
                "CSV_QUOTE_NOT_CLOSED",
                format!("Quote Not Closed: the parsing is finished with an opening quote at line {lines}"),
                lines,
                true,
            )),
        );
    }
    if was_quoting || !record.is_empty() || !field.is_empty() {
        on_field(&mut field, &mut record, &mut was_quoting);
        if let Some(e) = on_record(&mut record, &mut records, lines, true) {
            return (records, Some(e));
        }
    }
    (records, None)
}

/// ormize `readCsv`: the header and every record, the byte and row limits
/// enforced, NULL and empty cells sorted out. Nothing here knows a type.
pub fn read_csv(
    upload: &Value,
    limits: &CsvLimits,
    delimiter: Option<&str>,
) -> Result<CsvTable, CsvError> {
    let delimiter = delimiter.unwrap_or(",");
    check_delimiter(delimiter)?;
    let mut text = Vec::new();
    for chunk in chunks(upload)? {
        text.extend_from_slice(&chunk);
        if text.len() > limits.max_bytes {
            return Err(CsvError::new(
                "CSV_TOO_LARGE",
                format!("The CSV is larger than the {}-byte limit", limits.max_bytes),
            ));
        }
    }
    let (rows, failure) = parse(&text, delimiter.as_bytes());
    let failure = match failure {
        Some(f) if !f.late => return Err(f.error),
        other => other,
    };
    let mut rows = rows.into_iter();
    let mut table = None;
    if let Some(first) = rows.next() {
        let header = check_header(first)?;
        let mut records = Vec::new();
        for fields in rows {
            if records.len() >= limits.max_rows {
                return Err(CsvError::new(
                    "CSV_TOO_MANY_ROWS",
                    format!("The CSV has more than the {}-row limit", limits.max_rows),
                ));
            }
            records.push(CsvRecord {
                row: records.len() + 1,
                cells: to_cells(&header, fields),
            });
        }
        table = Some(CsvTable { header, records });
    }
    if let Some(f) = failure {
        return Err(f.error);
    }
    table.ok_or_else(|| CsvError::new("CSV_HEADER", "The CSV has no header row"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(text: &str) -> Result<CsvTable, CsvError> {
        read_csv(&json!(text), &CsvLimits::default(), None)
    }

    #[test]
    fn reads_like_csv_parse() {
        let t = read("\u{feff}a, b \r\n1,\"x,\"\"y\"\"\"\r\n\r\n\\N,\r\n").unwrap();
        assert_eq!(t.header, vec!["a", "b"]);
        assert_eq!(t.records.len(), 2);
        assert_eq!(
            t.records[0].cells,
            vec![
                ("a".into(), Some("1".into())),
                ("b".into(), Some("x,\"y\"".into()))
            ]
        );
        assert_eq!(t.records[1].cells, vec![("a".into(), None)]);
        assert_eq!(
            read("a,b\n1\n").unwrap_err().message,
            "Malformed CSV (line 2): Invalid Record Length: expect 2, got 1 on line 2"
        );
        assert_eq!(
            read("a\n\"x").unwrap_err().message,
            "Malformed CSV (line 2): Quote Not Closed: the parsing is finished with an opening quote at line 2"
        );
        let e = read("a\nx\"y\n").unwrap_err();
        assert!(e.is_plain());
        assert_eq!(
            e.message,
            "Invalid Opening Quote: a quote is found on field 0 at line 2, value is \"x\""
        );
        assert_eq!(read("").unwrap_err().code, "CSV_HEADER");
        assert_eq!(read("a,a\n").unwrap_err().column.as_deref(), Some("a"));
    }
}
