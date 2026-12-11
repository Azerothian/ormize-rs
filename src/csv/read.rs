//! Reading a CSV upload into a header and records (ormize `csv/source.ts`,
//! `csv/read.ts`), under the model's limits.
//!
//! The parser follows csv-parse as ormize configures it (`bom`, a one-byte
//! `delimiter`, `skip_empty_lines`, record delimiter discovered from the
//! first line end), down to its error messages and line numbers. With
//! [`RecordDelimiter::Any`] any line ending ends a record instead.

use serde_json::Value;

use super::{CsvError, CsvLimits, CsvNull, CSV_NULL};

/// How [`read_csv_with`], [`read_csv_bytes`] and [`read_csv_reader`] read.
/// The default is [`read_csv`]'s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CsvReadOptions {
    /// One character other than a quote or a newline (default `,`).
    pub delimiter: Option<String>,
    pub null: CsvNull,
    pub record_delimiter: RecordDelimiter,
    /// csv-parse's `relax_quotes`: a quote inside an unquoted field is data
    /// (`5" screen`), and a quoted field whose closing quote is followed by
    /// more text is kept as written, both quotes included (`"a"b` → `"a"b`),
    /// where the default fails with `Invalid Opening Quote` / `Invalid
    /// Closing Quote`. A field that starts with a quote is still quoted.
    pub relax_quotes: bool,
}

/// What ends a record outside quotes. Inside quotes a line ending is always
/// data and kept as written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RecordDelimiter {
    /// csv-parse's: the first line ending in the input (`\r\n`, `\n` or
    /// `\r`) is the only one; another is data, or an error after a closing
    /// quote.
    #[default]
    FirstLineEnding,
    /// Any of `\r\n`, `\n` or `\r`, mixed freely (Excel's `\r\n` records
    /// with `\n` in quoted cells, or tools that mix endings between
    /// records). A `\r\n` counts as one line, in quotes too.
    Any,
}

/// One row's cells by header name, in header order. With [`CsvNull::Marker`]
/// (the default) an empty cell is left out and the `\N` cell is `None`
/// (NULL); with [`CsvNull::Empty`] every column is there and an empty cell is
/// `None`.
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

fn to_cells(header: &[String], fields: Vec<String>, null: CsvNull) -> CsvCells {
    let mut cells = Vec::new();
    for (name, raw) in header.iter().zip(fields) {
        let v = match null {
            CsvNull::Marker if raw.is_empty() => continue,
            CsvNull::Marker if raw == CSV_NULL => None,
            CsvNull::Empty if raw.is_empty() => None,
            _ => Some(raw),
        };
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
        e.on_line(lines)
    } else {
        CsvError::plain(message)
    };
    ParseFailure { error, late }
}

/// The caps a record is held to while it is read.
#[derive(Clone, Copy)]
struct Caps {
    columns: Option<usize>,
    cell_bytes: Option<usize>,
}

/// A field is done: past a cap it is an error, otherwise it joins the record.
fn on_field(
    field: &mut Vec<u8>,
    record: &mut Vec<String>,
    was_quoting: &mut bool,
    records: &[Vec<String>],
    lines: usize,
    caps: Caps,
) -> Option<ParseFailure> {
    // the header is records[0]; a data row's number is its index
    let data_row = (!records.is_empty()).then_some(records.len());
    let failure = |e: CsvError| {
        let e = e.on_line(lines);
        let e = match data_row {
            Some(r) => e.at(r),
            None => e,
        };
        Some(ParseFailure {
            error: e,
            late: false,
        })
    };
    if let Some(max) = caps.cell_bytes {
        if field.len() > max {
            let index = record.len();
            let e = match records.first().and_then(|h| h.get(index)) {
                Some(name) => CsvError::new(
                    "CSV_CELL_TOO_LONG",
                    format!(
                        "Row {}: the \"{}\" cell is longer than the {max}-byte limit",
                        data_row.unwrap_or_default(),
                        name.trim()
                    ),
                )
                .column(name.trim()),
                None => CsvError::new(
                    "CSV_CELL_TOO_LONG",
                    format!(
                        "Header column {} is longer than the {max}-byte limit",
                        index + 1
                    ),
                ),
            };
            return failure(e.with_limit(max));
        }
    }
    record.push(String::from_utf8_lossy(field).into_owned());
    field.clear();
    *was_quoting = false;
    if let Some(max) = caps.columns {
        if record.len() > max {
            let mut e = CsvError::new(
                "CSV_TOO_MANY_COLUMNS",
                format!("The CSV has more than the {max}-column limit"),
            )
            .with_limit(max);
            e.detail_mut().fields = Some(super::to_u32(record.len()));
            return failure(e);
        }
    }
    None
}

/// csv-parse over the whole input: every record, and the error that stopped
/// it, if any.
fn parse(
    buf: &[u8],
    delimiter: &[u8],
    record_delimiter: RecordDelimiter,
    relax_quotes: bool,
    caps: Caps,
) -> (Vec<Vec<String>>, Option<ParseFailure>) {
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
    let any = record_delimiter == RecordDelimiter::Any;
    let is_rd = |rd: Option<&[u8]>, pos: usize| -> usize {
        if any {
            return discover(pos).map_or(0, <[u8]>::len);
        }
        match rd {
            Some(r) if buf[pos.min(len)..].starts_with(r) => r.len(),
            _ => 0,
        }
    };
    let mut on_record = |record: &mut Vec<String>,
                         records: &mut Vec<Vec<String>>,
                         lines: usize,
                         late: bool|
     -> Option<ParseFailure> {
        let n = record.len();
        let want = *expected.get_or_insert(n);
        if n != want {
            let mut failure = parse_error(
                "CSV_RECORD_INCONSISTENT_FIELDS_LENGTH",
                format!("Invalid Record Length: expect {want}, got {n} on line {lines}"),
                lines,
                late,
            );
            let d = failure.error.detail_mut();
            d.fields = Some(super::to_u32(n));
            d.header_fields = Some(super::to_u32(want));
            d.record = Some(super::to_u32(records.len()));
            return Some(failure);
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
        // csv-parse counts a quoted `\r\n` as two lines; `Any` as one (its
        // LF does the counting). Outside quotes a `\r\n` is stepped over whole.
        let quoted_crlf = any && quoting && chr == CR && buf.get(pos + 1) == Some(&LF);
        if chr == LF || (chr == CR && !quoted_crlf) {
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
                    let is_record = if any {
                        is_rd(None, pos + 1) > 0
                    } else if rd.is_none() {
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
                    if relax_quotes {
                        // csv-parse: the field so far, both quotes kept, and
                        // read on unquoted
                        quoting = false;
                        was_quoting = true;
                        field.insert(0, QUOTE);
                        field.push(chr);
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
                } else if relax_quotes && !field.is_empty() {
                    // data, below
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
                        if let Some(e) = on_field(
                            &mut field,
                            &mut record,
                            &mut was_quoting,
                            &records,
                            lines,
                            caps,
                        ) {
                            return (records, Some(e));
                        }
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
                    if let Some(e) = on_field(
                        &mut field,
                        &mut record,
                        &mut was_quoting,
                        &records,
                        lines,
                        caps,
                    ) {
                        return (records, Some(e));
                    }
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
        if let Some(e) = on_field(
            &mut field,
            &mut record,
            &mut was_quoting,
            &records,
            lines,
            caps,
        ) {
            return (records, Some(e));
        }
        if let Some(e) = on_record(&mut record, &mut records, lines, true) {
            return (records, Some(e));
        }
    }
    (records, None)
}

fn too_large(limits: &CsvLimits) -> CsvError {
    CsvError::new(
        "CSV_TOO_LARGE",
        format!("The CSV is larger than the {}-byte limit", limits.max_bytes),
    )
    .with_limit(limits.max_bytes)
}

/// ormize `readCsv`: the header and every record, the byte and row limits
/// enforced, NULL and empty cells sorted out. Nothing here knows a type.
pub fn read_csv(
    upload: &Value,
    limits: &CsvLimits,
    delimiter: Option<&str>,
) -> Result<CsvTable, CsvError> {
    read_csv_with(
        upload,
        limits,
        &CsvReadOptions {
            delimiter: delimiter.map(str::to_string),
            ..Default::default()
        },
    )
}

/// [`read_csv`] with the NULL spelling chosen.
pub fn read_csv_with(
    upload: &Value,
    limits: &CsvLimits,
    options: &CsvReadOptions,
) -> Result<CsvTable, CsvError> {
    check_delimiter(options.delimiter.as_deref().unwrap_or(","))?;
    let mut text = Vec::new();
    for chunk in chunks(upload)? {
        text.extend_from_slice(&chunk);
        if text.len() > limits.max_bytes {
            return Err(too_large(limits));
        }
    }
    table(&text, limits, options)
}

/// [`read_csv_with`] over bytes a caller already holds.
pub fn read_csv_bytes(
    bytes: &[u8],
    limits: &CsvLimits,
    options: &CsvReadOptions,
) -> Result<CsvTable, CsvError> {
    check_delimiter(options.delimiter.as_deref().unwrap_or(","))?;
    if bytes.len() > limits.max_bytes {
        return Err(too_large(limits));
    }
    table(bytes, limits, options)
}

/// [`read_csv_with`] over a reader, which is read no further than one byte
/// past `max_bytes`. A read failure is `CSV_UNSUPPORTED`.
pub fn read_csv_reader(
    reader: impl std::io::Read,
    limits: &CsvLimits,
    options: &CsvReadOptions,
) -> Result<CsvTable, CsvError> {
    use std::io::Read;
    check_delimiter(options.delimiter.as_deref().unwrap_or(","))?;
    let mut text = Vec::new();
    let cap = u64::try_from(limits.max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    reader
        .take(cap)
        .read_to_end(&mut text)
        .map_err(|_| unreadable())?;
    if text.len() > limits.max_bytes {
        return Err(too_large(limits));
    }
    table(&text, limits, options)
}

fn table(text: &[u8], limits: &CsvLimits, options: &CsvReadOptions) -> Result<CsvTable, CsvError> {
    let delimiter = options.delimiter.as_deref().unwrap_or(",");
    let caps = Caps {
        columns: limits.max_columns,
        cell_bytes: limits.max_cell_bytes,
    };
    let (rows, failure) = parse(
        text,
        delimiter.as_bytes(),
        options.record_delimiter,
        options.relax_quotes,
        caps,
    );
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
                )
                .with_limit(limits.max_rows)
                .in_record(records.len() + 1));
            }
            records.push(CsvRecord {
                row: records.len() + 1,
                cells: to_cells(&header, fields, options.null),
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
    use crate::csv::CsvDetail;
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

    #[test]
    fn reads_bytes_and_readers() {
        let text = "a,b\r\n1,\\N\r\n";
        let limits = CsvLimits::default();
        let options = CsvReadOptions::default();
        let want = read(text).unwrap();
        let by_bytes = read_csv_bytes(text.as_bytes(), &limits, &options).unwrap();
        let by_reader = read_csv_reader(text.as_bytes(), &limits, &options).unwrap();
        for t in [&by_bytes, &by_reader] {
            assert_eq!(t.header, want.header);
            assert_eq!(t.records[0].cells, want.records[0].cells);
        }
        // not UTF-8: read as bytes, as `$base64` is
        let latin = b"a\n\xe9\n";
        let t = read_csv_bytes(latin, &limits, &options).unwrap();
        assert_eq!(
            t.records[0].cells,
            vec![("a".into(), Some("\u{fffd}".into()))]
        );

        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("gone"))
            }
        }
        assert_eq!(
            read_csv_reader(Broken, &limits, &options).unwrap_err().code,
            "CSV_UNSUPPORTED"
        );
        // a reader is not read past the limit
        let small = CsvLimits {
            max_bytes: 4,
            ..Default::default()
        };
        let mut endless = std::io::repeat(b'a');
        let e = read_csv_reader(&mut endless, &small, &options).unwrap_err();
        assert_eq!((e.code, e.detail().limit), ("CSV_TOO_LARGE", Some(4)));
        let e = read_csv_bytes(b"a,b\n1,2\n", &small, &options).unwrap_err();
        assert_eq!((e.code, e.detail().limit), ("CSV_TOO_LARGE", Some(4)));
    }

    #[test]
    fn null_options() {
        let marker = CsvReadOptions::default();
        let empty = CsvReadOptions {
            null: CsvNull::Empty,
            ..Default::default()
        };
        // (null, text, first record's cells)
        let cases: Vec<(&CsvReadOptions, &str, CsvCells)> = vec![
            (
                &marker,
                "a,b,c\n,\\N,x\n",
                vec![("b".into(), None), ("c".into(), Some("x".into()))],
            ),
            (
                &empty,
                "a,b,c\n,\\N,x\n",
                vec![
                    ("a".into(), None),
                    ("b".into(), Some("\\N".into())),
                    ("c".into(), Some("x".into())),
                ],
            ),
            // a quoted empty cell is empty too
            (
                &empty,
                "a,b\n\"\",y\n",
                vec![("a".into(), None), ("b".into(), Some("y".into()))],
            ),
        ];
        for (i, (options, text, cells)) in cases.into_iter().enumerate() {
            let t = read_csv_bytes(text.as_bytes(), &CsvLimits::default(), options).unwrap();
            assert_eq!(t.records[0].cells, cells, "case {i}");
        }
        let t = read_csv_with(
            &json!("a;b\n;1\n"),
            &CsvLimits::default(),
            &CsvReadOptions {
                delimiter: Some(";".into()),
                null: CsvNull::Empty,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            t.records[0].cells,
            vec![("a".into(), None), ("b".into(), Some("1".into()))]
        );
    }

    /// Line endings and quotes: every record's fields, or the error message.
    #[test]
    fn line_endings_and_quotes() {
        let first = CsvReadOptions::default();
        let any = CsvReadOptions {
            record_delimiter: RecordDelimiter::Any,
            null: CsvNull::Empty,
            ..Default::default()
        };
        let relaxed = CsvReadOptions {
            relax_quotes: true,
            null: CsvNull::Empty,
            ..Default::default()
        };
        let relaxed_any = CsvReadOptions {
            relax_quotes: true,
            ..any.clone()
        };
        type Want = Result<Vec<Vec<&'static str>>, &'static str>;
        // (options, text, header and records as raw fields)
        let cases: Vec<(&CsvReadOptions, &str, Want)> = vec![
            // Excel: `\r\n` records, `\n` inside a quoted cell
            (
                &any,
                "a,b\r\n\"x\ny\",1\r\n2,3\r\n",
                Ok(vec![vec!["a", "b"], vec!["x\ny", "1"], vec!["2", "3"]]),
            ),
            // the header's quoted cell holds `\n`
            (
                &any,
                "\"a\nb\",c\r\n1,2\r\n3,4\r\n",
                Ok(vec![vec!["a\nb", "c"], vec!["1", "2"], vec!["3", "4"]]),
            ),
            // records alternate `\r\n` and `\n`
            (
                &any,
                "a,b\r\n1,2\n3,4\r\n5,6\n7,8",
                Ok(vec![
                    vec!["a", "b"],
                    vec!["1", "2"],
                    vec!["3", "4"],
                    vec!["5", "6"],
                    vec!["7", "8"],
                ]),
            ),
            // a bare `\r` file, under either option
            (
                &any,
                "a,b\r1,2\r3,4\r",
                Ok(vec![vec!["a", "b"], vec!["1", "2"], vec!["3", "4"]]),
            ),
            (
                &first,
                "a,b\r1,2\r3,4\r",
                Ok(vec![vec!["a", "b"], vec!["1", "2"], vec!["3", "4"]]),
            ),
            // no line ending after the last record, with and without quotes
            (
                &any,
                "a,b\n1,2\r\n3,\"4\"",
                Ok(vec![vec!["a", "b"], vec!["1", "2"], vec!["3", "4"]]),
            ),
            // a quoted `\r\n`, and a quoted bare `\r`, are kept as written
            (
                &any,
                "a,b\n\"x\r\ny\",\"p\rq\"\n",
                Ok(vec![vec!["a", "b"], vec!["x\r\ny", "p\rq"]]),
            ),
            (
                &first,
                "a,b\r\n\"x\r\ny\",1\r\n",
                Ok(vec![vec!["a", "b"], vec!["x\r\ny", "1"]]),
            ),
            // a blank line of any ending is skipped
            (
                &any,
                "a\r\n\n\r1\r\n\r\n",
                Ok(vec![vec!["a"], vec!["1"]]),
            ),
            // the default keeps csv-parse's first line ending
            (
                &first,
                "a,b\r\n\"x\ny\",1\r\n2,3\n4,5\r\n",
                Err("Malformed CSV (line 5): Invalid Record Length: expect 2, got 3 on line 5"),
            ),
            (
                &first,
                "a,\"b\"\n1,\"2\"\r\n",
                Err("Malformed CSV (line 2): Invalid Closing Quote: got \"\r\" at line 2 instead of delimiter, record delimiter, trimable character (if activated) or comment"),
            ),
            (
                &any,
                "a,\"b\"\n1,\"2\"\r\n",
                Ok(vec![vec!["a", "b"], vec!["1", "2"]]),
            ),
            // a wrong-length record still says where, lines counted per ending
            (
                &any,
                "a,b\r\n\"x\r\ny\",1\n\r2\r\n",
                Err("Malformed CSV (line 5): Invalid Record Length: expect 2, got 1 on line 5"),
            ),
            // relaxed quotes: a bare quote mid-field, and ending a field
            (
                &relaxed,
                "a,b\n5\" screen,1\n2,12\"\n",
                Ok(vec![vec!["a", "b"], vec!["5\" screen", "1"], vec!["2", "12\""]]),
            ),
            (
                &first,
                "a,b\n5\" screen,1\n",
                Err("Invalid Opening Quote: a quote is found on field 0 at line 2, value is \"5\""),
            ),
            // only a leading quote quotes: here the delimiter ends the field
            (
                &relaxed,
                "a,b\n5\"x,y\"\n",
                Ok(vec![vec!["a", "b"], vec!["5\"x", "y\""]]),
            ),
            // text after a closing quote: the field kept as written
            (
                &relaxed,
                "a,b\n\"5\" screen,\"x\"\"y\"z\n",
                Ok(vec![vec!["a", "b"], vec!["\"5\" screen", "\"x\"y\"z"]]),
            ),
            (
                &first,
                "a,b\n\"5\" screen,1\n",
                Err("Malformed CSV (line 2): Invalid Closing Quote: got \" \" at line 2 instead of delimiter, record delimiter, trimable character (if activated) or comment"),
            ),
            // relaxed quotes with mixed line endings
            (
                &relaxed_any,
                "a,b\r\n5\" x,\"q\ny\"\n6\",7\r8,9\"\r\n",
                Ok(vec![
                    vec!["a", "b"],
                    vec!["5\" x", "q\ny"],
                    vec!["6\"", "7"],
                    vec!["8", "9\""],
                ]),
            ),
            (
                &relaxed,
                "a,b\r\n5\" x,1\n6\",7\r\n",
                Err("Malformed CSV (line 3): Invalid Record Length: expect 2, got 3 on line 3"),
            ),
        ];
        for (i, (options, text, want)) in cases.into_iter().enumerate() {
            let got = read_csv_bytes(text.as_bytes(), &CsvLimits::default(), options)
                .map(|t| {
                    let mut rows = vec![t.header.iter().map(String::as_str).collect::<Vec<_>>()];
                    let n = t.header.len();
                    for r in &t.records {
                        assert_eq!(r.cells.len(), n, "case {i}");
                    }
                    rows.extend(t.records.iter().map(|r| {
                        r.cells
                            .iter()
                            .map(|(_, v)| v.as_deref().unwrap_or(""))
                            .collect::<Vec<_>>()
                    }));
                    rows.into_iter()
                        .map(|r| r.into_iter().map(str::to_string).collect::<Vec<_>>())
                        .collect::<Vec<_>>()
                })
                .map_err(|e| e.message);
            let want = want
                .map(|rows| {
                    rows.into_iter()
                        .map(|r| r.into_iter().map(str::to_string).collect::<Vec<_>>())
                        .collect::<Vec<_>>()
                })
                .map_err(str::to_string);
            assert_eq!(got, want, "case {i}");
        }
    }

    /// Every limit and parse error: its code, and the counts a caller can
    /// word its own message from.
    #[test]
    fn errors_carry_counts() {
        let caps = CsvLimits {
            max_rows: 2,
            max_bytes: 64,
            max_columns: Some(3),
            max_cell_bytes: Some(5),
            ..Default::default()
        };
        struct Case {
            any: bool,
            text: &'static str,
            code: &'static str,
            row: Option<u32>,
            column: Option<&'static str>,
            detail: CsvDetail,
            message: &'static str,
        }
        let d = CsvDetail::default();
        let cases = [
            Case {
                any: false,
                text: "a,b\n1\n",
                code: "CSV_PARSE",
                row: None,
                column: None,
                detail: CsvDetail {
                    record: Some(1),
                    line: Some(2),
                    fields: Some(1),
                    header_fields: Some(2),
                    ..d
                },
                message: "Malformed CSV (line 2): Invalid Record Length: expect 2, got 1 on line 2",
            },
            Case {
                // a quoted line break: the line is not the row
                any: false,
                text: "a,b\n\"x\ny\",1\n2,3,4\n",
                code: "CSV_PARSE",
                row: None,
                column: None,
                detail: CsvDetail {
                    record: Some(2),
                    line: Some(4),
                    fields: Some(3),
                    header_fields: Some(2),
                    ..d
                },
                message: "Malformed CSV (line 4): Invalid Record Length: expect 2, got 3 on line 4",
            },
            Case {
                any: false,
                text: "a\n\"x",
                code: "CSV_PARSE",
                row: None,
                column: None,
                detail: CsvDetail { line: Some(2), ..d },
                message: "Malformed CSV (line 2): Quote Not Closed: the parsing is finished with an opening quote at line 2",
            },
            Case {
                any: false,
                text: "a\n1\n2\n3\n",
                code: "CSV_TOO_MANY_ROWS",
                row: None,
                column: None,
                detail: CsvDetail {
                    record: Some(3),
                    limit: Some(2),
                    ..d
                },
                message: "The CSV has more than the 2-row limit",
            },
            Case {
                any: false,
                text: "a,b,c,d\n",
                code: "CSV_TOO_MANY_COLUMNS",
                row: None,
                column: None,
                detail: CsvDetail {
                    line: Some(1),
                    fields: Some(4),
                    limit: Some(3),
                    ..d
                },
                message: "The CSV has more than the 3-column limit",
            },
            Case {
                any: false,
                text: "a,b,c\n1,2,3,4\n",
                code: "CSV_TOO_MANY_COLUMNS",
                row: Some(1),
                column: None,
                detail: CsvDetail {
                    line: Some(2),
                    fields: Some(4),
                    limit: Some(3),
                    ..d
                },
                message: "The CSV has more than the 3-column limit",
            },
            Case {
                any: false,
                text: "a,b\n1,\"12345\"\n2,\"12\"\"456\"\n",
                code: "CSV_CELL_TOO_LONG",
                row: Some(2),
                column: Some("b"),
                detail: CsvDetail {
                    line: Some(3),
                    limit: Some(5),
                    ..d
                },
                message: "Row 2: the \"b\" cell is longer than the 5-byte limit",
            },
            Case {
                any: false,
                text: "a,longname\n",
                code: "CSV_CELL_TOO_LONG",
                row: None,
                column: None,
                detail: CsvDetail {
                    line: Some(1),
                    limit: Some(5),
                    ..d
                },
                message: "Header column 2 is longer than the 5-byte limit",
            },
            Case {
                any: false,
                text: "a,b\n123456,1\n",
                code: "CSV_CELL_TOO_LONG",
                row: Some(1),
                column: Some("a"),
                detail: CsvDetail {
                    line: Some(2),
                    limit: Some(5),
                    ..d
                },
                message: "Row 1: the \"a\" cell is longer than the 5-byte limit",
            },
            // `Any`: the caps count rows and cells across mixed endings
            Case {
                any: true,
                text: "a\r\n1\n\"x\r\ny\"\r3\r\n",
                code: "CSV_TOO_MANY_ROWS",
                row: None,
                column: None,
                detail: CsvDetail {
                    record: Some(3),
                    limit: Some(2),
                    ..d
                },
                message: "The CSV has more than the 2-row limit",
            },
            Case {
                // a quoted `\r\n` is two of the cell's bytes
                any: true,
                text: "a,b\n1,\"x\r\nyz\"\r\n2,\"x\r\nyzw\"\n",
                code: "CSV_CELL_TOO_LONG",
                row: Some(2),
                column: Some("b"),
                detail: CsvDetail {
                    line: Some(5),
                    limit: Some(5),
                    ..d
                },
                message: "Row 2: the \"b\" cell is longer than the 5-byte limit",
            },
        ];
        let any = CsvReadOptions {
            record_delimiter: RecordDelimiter::Any,
            ..Default::default()
        };
        for (i, c) in cases.iter().enumerate() {
            let options = if c.any {
                &any
            } else {
                &CsvReadOptions::default()
            };
            let e = read_csv_bytes(c.text.as_bytes(), &caps, options).unwrap_err();
            assert_eq!(e.code, c.code, "case {i}");
            assert_eq!(e.message, c.message, "case {i}");
            assert_eq!(e.row, c.row, "case {i}");
            assert_eq!(e.column.as_deref(), c.column, "case {i}");
            assert_eq!(e.detail(), c.detail, "case {i}");
            assert_eq!(e.data_row(), c.row.or(c.detail.record), "case {i}");
        }
        // without caps (the default), none of these fire
        assert!(read("a,b,c,d\n1234567,2,3,4\n").is_ok());
    }
}
