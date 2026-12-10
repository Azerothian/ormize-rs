//! A CSV header name as a path into the write a row makes (ormize
//! `csv/header.ts`), and the cell readers a surface types cells with
//! (`csv/cells.ts`).
//!
//! ```text
//! owner.create.name      the created owner's `name`
//! tags.add[1].label      a second, separate `add` entry
//! where.rank[gte]        (top level) match the rows to update or delete
//! ```
//!
//! `?` may stand in for `.`; a trailing `[op]` (or `[Op.op]`) names a filter
//! operator; a `[n]` picks a list entry. Resolving a path against a model's
//! input is the surface's work.

use serde_json::Value;

use super::CsvError;

/// One step of a header path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub name: String,
    pub index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderPath {
    pub segments: Vec<Segment>,
    /// The operator a trailing `[op]` named, `Op.` removed.
    pub op: Option<String>,
}

/// The reference marker of a multi-file import.
pub const CSV_REF: &str = "@ref";
/// The top-level filter prefix.
pub const CSV_WHERE: &str = "where";

/// `….@ref` (not the label column itself).
pub fn is_ref_header(header: &str) -> bool {
    header != CSV_REF && (header.ends_with(".@ref") || header.ends_with("?@ref"))
}

/// `where.<field>…`: a match column.
pub fn is_where_header(header: &str) -> bool {
    header.starts_with("where.") || header.starts_with("where?")
}

fn bad(header: &str, why: String) -> CsvError {
    CsvError::new("CSV_HEADER", format!("Header \"{header}\" {why}")).column(header)
}

/// Split on `.` / `?` outside brackets.
fn split_path(header: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth: i32 = 0;
    let mut current = String::new();
    for ch in header.chars() {
        match ch {
            '[' => depth += 1,
            ']' => depth -= 1,
            '.' | '?' if depth == 0 => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    parts.push(current);
    parts
}

/// `^([^.?[\]]+)((?:\[[^\]]*\])*)$`: the name and its bracket groups.
fn segment_parts(part: &str) -> Option<(&str, Vec<&str>)> {
    let end = part.find(['[', ']', '.', '?']).unwrap_or(part.len());
    let name = &part[..end];
    if name.is_empty() {
        return None;
    }
    let mut rest = &part[end..];
    let mut brackets = Vec::new();
    while !rest.is_empty() {
        let inner = rest.strip_prefix('[')?;
        let close = inner.find(']')?;
        brackets.push(&inner[..close]);
        rest = &inner[close + 1..];
    }
    Some((name, brackets))
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// ormize `parseCsvHeader`.
pub fn parse_header(header: &str) -> Result<HeaderPath, CsvError> {
    let parts = split_path(header);
    let last = parts.len() - 1;
    let mut segments = Vec::new();
    let mut op: Option<String> = None;
    for (i, part) in parts.iter().enumerate() {
        let Some((name, brackets)) = segment_parts(part) else {
            return Err(bad(
                header,
                if part.is_empty() {
                    "has an empty segment".into()
                } else {
                    format!("has a malformed segment \"{part}\"")
                },
            ));
        };
        let mut segment = Segment {
            name: name.trim().to_string(),
            index: None,
        };
        for inner in brackets {
            let text = inner.trim();
            if !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()) {
                if segment.index.is_some() || op.is_some() {
                    return Err(bad(
                        header,
                        format!("has more than one index on \"{}\"", segment.name),
                    ));
                }
                // JS `Number(text)`: huge indexes stay usable as keys
                segment.index = Some(text.parse::<usize>().unwrap_or(usize::MAX));
            } else if is_identifier(text.strip_prefix("Op.").unwrap_or(text)) {
                if i != last || op.is_some() {
                    return Err(bad(
                        header,
                        format!("names an operator \"[{text}]\" anywhere but at the end"),
                    ));
                }
                op = Some(text.strip_prefix("Op.").unwrap_or(text).to_string());
            } else {
                return Err(bad(
                    header,
                    format!("has a bracket \"[{text}]\" that is neither an index nor an operator"),
                ));
            }
        }
        segments.push(segment);
    }
    Ok(HeaderPath { segments, op })
}

/// A header naming a side table's field ([`crate::side`]): `reports.category`
/// (an input), `where.reports.category[gte]` (a match column).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideHeader {
    /// The flat field (`reports.category`), as inputs and filters name it.
    pub field: String,
    /// A `where.` match column.
    pub filter: bool,
    /// The operator a trailing `[op]` names.
    pub op: Option<String>,
}

/// Route a header whose path starts with one of `model`'s side names (after
/// a top-level `where`) to the side's flat field: a side prefix wins over
/// the relationship reading of `.` (a side cannot share a relationship's
/// name: the registry refuses it). `Ok(None)`: not a side header. A side
/// prefix followed by anything but one of its fields is refused
/// (`CSV_HEADER`).
pub fn side_header(
    model: &crate::model::Model,
    header: &str,
) -> Result<Option<SideHeader>, CsvError> {
    if model.sides.is_empty() {
        return Ok(None);
    }
    let path = parse_header(header)?;
    let mut segs: &[Segment] = &path.segments;
    let filter = segs.len() > 2 && segs[0].name == CSV_WHERE && segs[0].index.is_none();
    if filter {
        segs = &segs[1..];
    }
    let Some(side) = segs.first().and_then(|s| model.sides.get(&s.name)) else {
        return Ok(None);
    };
    match segs {
        [s, f] if s.index.is_none() && f.index.is_none() && side.fields.contains_key(&f.name) => {
            Ok(Some(SideHeader {
                field: side.flat(&f.name),
                filter,
                op: path.op.clone(),
            }))
        }
        _ => Err(bad(
            header,
            format!(
                "names side table \"{}\" of {}, but not one of its fields",
                side.name, model.name
            ),
        )),
    }
}

// ----- cells ------------------------------------------------------------------

fn invalid(raw: &str, what: &str) -> CsvError {
    CsvError::new(
        "CSV_ROW_INVALID",
        format!(
            "{} is not {what}",
            serde_json::to_string(raw).unwrap_or_default()
        ),
    )
}

/// JS `Number(text)` for the forms a spreadsheet writes.
fn js_number(text: &str) -> Option<f64> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    let parsed = if let Some(h) = lower.strip_prefix("0x") {
        i64::from_str_radix(h, 16).ok().map(|v| v as f64)
    } else if let Some(b) = lower.strip_prefix("0b") {
        i64::from_str_radix(b, 2).ok().map(|v| v as f64)
    } else if let Some(o) = lower.strip_prefix("0o") {
        i64::from_str_radix(o, 8).ok().map(|v| v as f64)
    } else if lower.contains("inf") || lower.contains("nan") {
        // `Infinity` parses but is not finite; nothing else spelled so is a number
        None
    } else {
        t.parse::<f64>().ok()
    };
    parsed
}

/// ormize `csvNumber`.
pub fn csv_number(raw: &str, integer: bool) -> Result<Value, CsvError> {
    match js_number(raw) {
        Some(n) if n.is_finite() && (!integer || n.fract() == 0.0) => {
            Ok(if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
                Value::from(n as i64)
            } else {
                serde_json::Number::from_f64(n)
                    .map(Value::Number)
                    .unwrap_or(Value::Null)
            })
        }
        _ => Err(invalid(
            raw,
            if integer { "an integer" } else { "a number" },
        )),
    }
}

/// ormize `csvBoolean`.
pub fn csv_boolean(raw: &str) -> Result<Value, CsvError> {
    match raw.trim().to_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(Value::Bool(true)),
        "false" | "0" | "no" => Ok(Value::Bool(false)),
        _ => Err(invalid(raw, "a boolean")),
    }
}

/// ormize `csvJson`.
pub fn csv_json(raw: &str) -> Result<Value, CsvError> {
    serde_json::from_str(raw).map_err(|_| invalid(raw, "valid JSON"))
}

/// ormize `csvList`: a JSON array, or `a|b|c`.
pub fn csv_list(raw: &str) -> Result<Vec<Value>, CsvError> {
    if raw.trim_start().starts_with('[') {
        return match csv_json(raw)? {
            Value::Array(a) => Ok(a),
            _ => Err(invalid(raw, "a list")),
        };
    }
    Ok(raw.split('|').map(|s| Value::String(s.into())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let p = parse_header("tags.add[1].label[Op.in]").unwrap();
        assert_eq!(p.segments.len(), 3);
        assert_eq!(p.segments[1].index, Some(1));
        assert_eq!(p.op.as_deref(), Some("in"));
        assert!(parse_header("a..b").is_err());
        assert!(parse_header("a[eq].b").is_err());
        assert!(parse_header("a[x-y]").is_err());
        assert!(is_ref_header("owner.@ref") && !is_ref_header("@ref"));
        assert!(is_where_header("where?name"));
    }

    #[test]
    fn cells() {
        assert_eq!(csv_number(" 42 ", true).unwrap(), Value::from(42));
        assert!(csv_number("1.5", true).is_err());
        assert!(csv_number("", false).is_err());
        assert_eq!(csv_boolean("YES").unwrap(), Value::Bool(true));
        assert_eq!(csv_list("a|b").unwrap().len(), 2);
    }
}
