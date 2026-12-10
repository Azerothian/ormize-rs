//! Column types and values (sea-query's, which every adapter speaks) ↔
//! gqlize data types and JSON.

use sea_query::{ColumnType, StringLen, Value as DbValue};
use serde_json::Value;

use crate::adapter::Backend;
use crate::definition::DataType;
use crate::OrmError;

/// The gqlize (Sequelize) data type a column type corresponds to. It
/// decides the GraphQL type exactly as the Sequelize adapter's mapper would.
pub fn data_type(t: &ColumnType) -> DataType {
    let named = DataType::new;
    match t {
        ColumnType::Char(_) => named("CHAR"),
        ColumnType::String(StringLen::N(n)) => DataType {
            name: "STRING".into(),
            args: vec![Value::from(*n)],
        },
        ColumnType::String(_) => named("STRING"),
        ColumnType::Text => named("TEXT"),
        ColumnType::TinyInteger | ColumnType::TinyUnsigned => named("TINYINT"),
        ColumnType::SmallInteger | ColumnType::SmallUnsigned => named("SMALLINT"),
        ColumnType::Integer | ColumnType::Unsigned => named("INTEGER"),
        ColumnType::BigInteger | ColumnType::BigUnsigned => named("BIGINT"),
        ColumnType::Float => named("FLOAT"),
        ColumnType::Double => named("DOUBLE"),
        ColumnType::Decimal(p) | ColumnType::Money(p) => match p {
            Some((a, b)) => DataType {
                name: "DECIMAL".into(),
                args: vec![Value::from(*a), Value::from(*b)],
            },
            None => named("DECIMAL"),
        },
        ColumnType::DateTime | ColumnType::Timestamp | ColumnType::TimestampWithTimeZone => {
            named("DATE")
        }
        ColumnType::Date => named("DATEONLY"),
        ColumnType::Time => named("TIME"),
        ColumnType::Boolean => named("BOOLEAN"),
        ColumnType::Json | ColumnType::JsonBinary => named("JSON"),
        ColumnType::Uuid => named("UUID"),
        ColumnType::Binary(_) | ColumnType::VarBinary(_) | ColumnType::Blob => named("BLOB"),
        ColumnType::Enum { variants, .. } => DataType {
            name: "ENUM".into(),
            args: variants
                .iter()
                .map(|v| Value::String(v.to_string()))
                .collect(),
        },
        ColumnType::Cidr => named("CIDR"),
        ColumnType::Inet => named("INET"),
        ColumnType::MacAddr => named("MACADDR"),
        ColumnType::Custom(_) => match crate::geometry::Geometry::from_column_type(t) {
            Some(g) => g.data_type(),
            None => named("STRING"),
        },
        _ => named("STRING"),
    }
}

fn bad(t: &ColumnType, v: &Value) -> OrmError {
    OrmError::msg(format!("cannot store {v} in a {t:?} column"))
}

/// A JSON value as the value a column of type `t` takes.
pub fn to_db_value(t: &ColumnType, v: &Value) -> Result<DbValue, OrmError> {
    let null = v.is_null();
    let int = || {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    };
    let float = || {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    };
    let text = || match v {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        other => Some(other.to_string()),
    };
    Ok(match t {
        ColumnType::Boolean => DbValue::Bool(if null {
            None
        } else {
            Some(
                v.as_bool()
                    .or_else(|| v.as_i64().map(|i| i != 0))
                    .ok_or_else(|| bad(t, v))?,
            )
        }),
        ColumnType::TinyInteger => DbValue::TinyInt(if null {
            None
        } else {
            Some(int().ok_or_else(|| bad(t, v))? as i8)
        }),
        ColumnType::SmallInteger => DbValue::SmallInt(if null {
            None
        } else {
            Some(int().ok_or_else(|| bad(t, v))? as i16)
        }),
        ColumnType::Integer => DbValue::Int(if null {
            None
        } else {
            Some(int().ok_or_else(|| bad(t, v))? as i32)
        }),
        ColumnType::BigInteger => DbValue::BigInt(if null {
            None
        } else {
            Some(int().ok_or_else(|| bad(t, v))?)
        }),
        ColumnType::TinyUnsigned => DbValue::TinyUnsigned(if null {
            None
        } else {
            Some(int().ok_or_else(|| bad(t, v))? as u8)
        }),
        ColumnType::SmallUnsigned => DbValue::SmallUnsigned(if null {
            None
        } else {
            Some(int().ok_or_else(|| bad(t, v))? as u16)
        }),
        ColumnType::Unsigned => DbValue::Unsigned(if null {
            None
        } else {
            Some(int().ok_or_else(|| bad(t, v))? as u32)
        }),
        ColumnType::BigUnsigned => DbValue::BigUnsigned(if null {
            None
        } else {
            Some(int().ok_or_else(|| bad(t, v))? as u64)
        }),
        ColumnType::Float => DbValue::Float(if null {
            None
        } else {
            Some(float().ok_or_else(|| bad(t, v))? as f32)
        }),
        ColumnType::Double => DbValue::Double(if null {
            None
        } else {
            Some(float().ok_or_else(|| bad(t, v))?)
        }),
        ColumnType::Decimal(_) | ColumnType::Money(_) => DbValue::Decimal(if null {
            None
        } else {
            let s = text().ok_or_else(|| bad(t, v))?;
            Some(s.parse::<rust_decimal::Decimal>().map_err(|_| bad(t, v))?)
        }),
        ColumnType::Json | ColumnType::JsonBinary => DbValue::Json(if null {
            None
        } else {
            Some(Box::new(v.clone()))
        }),
        ColumnType::Uuid => DbValue::Uuid(if null {
            None
        } else {
            Some(
                text()
                    .and_then(|s| s.parse::<uuid::Uuid>().ok())
                    .ok_or_else(|| bad(t, v))?,
            )
        }),
        ColumnType::DateTime | ColumnType::Timestamp => DbValue::TimeDateTime(if null {
            None
        } else {
            let d = parse_datetime(&text().ok_or_else(|| bad(t, v))?).ok_or_else(|| bad(t, v))?;
            Some(time::PrimitiveDateTime::new(d.date(), d.time()))
        }),
        ColumnType::TimestampWithTimeZone => DbValue::TimeDateTimeWithTimeZone(if null {
            None
        } else {
            Some(parse_datetime(&text().ok_or_else(|| bad(t, v))?).ok_or_else(|| bad(t, v))?)
        }),
        ColumnType::Date => DbValue::TimeDate(if null {
            None
        } else {
            Some(parse_date(&text().ok_or_else(|| bad(t, v))?).ok_or_else(|| bad(t, v))?)
        }),
        ColumnType::Time => DbValue::TimeTime(if null {
            None
        } else {
            Some(parse_time(&text().ok_or_else(|| bad(t, v))?).ok_or_else(|| bad(t, v))?)
        }),
        ColumnType::Binary(_) | ColumnType::VarBinary(_) | ColumnType::Blob => {
            DbValue::Bytes(text().map(|s| s.into_bytes()))
        }
        // a geometry column's GeoJSON, as text (the entity wraps it in
        // `ST_GeomFromGeoJSON`; see [`crate::geometry`])
        ColumnType::Custom(_) if crate::geometry::Geometry::from_column_type(t).is_some() => {
            DbValue::String(match v {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                Value::Object(_) => Some(v.to_string()),
                _ => return Err(bad(t, v)),
            })
        }
        _ => DbValue::String(text()),
    })
}

pub use crate::dates::{parse_date, parse_datetime, parse_time};

/// The other spellings of a date-time value (or of a typed `NULL`): SeaORM
/// maps a timestamp column to `TimeDateTimeWithTimeZone` or `TimeDateTime`
/// (and, with the `chrono` feature, to one of several chrono types:
/// `DateTimeWithTimeZone`, `DateTimeUtc`, `DateTimeLocal`, `DateTime`), and
/// its `ActiveModel` only takes the variant of the field's own type, so the
/// entity tries these in turn. A time-zone-aware value is the same instant
/// in UTC; a naive one is read as UTC.
pub fn flavours(v: &DbValue) -> Vec<DbValue> {
    if let Some(d) = crate::dates::instant(v) {
        let out = vec![
            DbValue::TimeDateTimeWithTimeZone(d),
            DbValue::TimeDateTime(d.map(|d| time::PrimitiveDateTime::new(d.date(), d.time()))),
        ];
        #[cfg(feature = "chrono")]
        let out = [out, crate::dates::chrono_compat::flavours(d)].concat();
        return out.into_iter().filter(|x| x != v).collect();
    }
    #[cfg(feature = "chrono")]
    if let Some(c) = crate::dates::chrono_compat::of_plain(&crate::dates::canonical(v.clone())) {
        return vec![c];
    }
    if crate::adapter::is_null(v) {
        // a `NULL` of one type is not a `NULL` of another to SeaORM
        let out: Vec<DbValue> = [
            ColumnType::Boolean,
            ColumnType::TinyInteger,
            ColumnType::SmallInteger,
            ColumnType::Integer,
            ColumnType::BigInteger,
            ColumnType::TinyUnsigned,
            ColumnType::SmallUnsigned,
            ColumnType::Unsigned,
            ColumnType::BigUnsigned,
            ColumnType::Float,
            ColumnType::Double,
            ColumnType::Decimal(None),
            ColumnType::Json,
            ColumnType::Uuid,
            ColumnType::DateTime,
            ColumnType::TimestampWithTimeZone,
            ColumnType::Date,
            ColumnType::Time,
            ColumnType::Blob,
            ColumnType::Text,
        ]
        .iter()
        .map(null_of)
        .collect();
        #[cfg(feature = "chrono")]
        let out = [out, crate::dates::chrono_compat::nulls()].concat();
        return out.into_iter().filter(|x| x != v).collect();
    }
    vec![]
}

/// `Date#toISOString()`.
pub fn iso(d: time::OffsetDateTime) -> String {
    crate::dates::iso(d)
}

/// A SeaORM value as JSON (what Sequelize would have handed gqlize).
pub fn from_db_value(v: DbValue) -> Value {
    match crate::dates::canonical(v) {
        DbValue::Bool(b) => b.map(Value::Bool).unwrap_or(Value::Null),
        DbValue::TinyInt(i) => i.map(Value::from).unwrap_or(Value::Null),
        DbValue::SmallInt(i) => i.map(Value::from).unwrap_or(Value::Null),
        DbValue::Int(i) => i.map(Value::from).unwrap_or(Value::Null),
        DbValue::BigInt(i) => i.map(Value::from).unwrap_or(Value::Null),
        DbValue::TinyUnsigned(i) => i.map(Value::from).unwrap_or(Value::Null),
        DbValue::SmallUnsigned(i) => i.map(Value::from).unwrap_or(Value::Null),
        DbValue::Unsigned(i) => i.map(Value::from).unwrap_or(Value::Null),
        DbValue::BigUnsigned(i) => i.map(Value::from).unwrap_or(Value::Null),
        // a REAL's shortest decimal form (`0.1`, not `0.10000000149011612`),
        // as the database prints it to the JS driver
        DbValue::Float(f) => f
            .map(|f| crate::js_number(f.to_string().parse::<f64>().unwrap_or(f as f64)))
            .unwrap_or(Value::Null),
        DbValue::Double(f) => f.map(crate::js_number).unwrap_or(Value::Null),
        DbValue::String(s) => s.map(Value::String).unwrap_or(Value::Null),
        DbValue::Char(c) => c
            .map(|c| Value::String(c.to_string()))
            .unwrap_or(Value::Null),
        DbValue::Bytes(b) => b
            .map(|b| Value::String(String::from_utf8_lossy(&b).into_owned()))
            .unwrap_or(Value::Null),
        DbValue::Json(j) => j.map(|j| *j).unwrap_or(Value::Null),
        // with its scale (`10.50`); [`driver_value`] types it per database
        DbValue::Decimal(d) => d
            .map(|d| Value::String(d.to_string()))
            .unwrap_or(Value::Null),
        DbValue::Uuid(u) => u
            .map(|u| Value::String(u.to_string()))
            .unwrap_or(Value::Null),
        DbValue::TimeDate(d) => d
            .map(|d| Value::String(crate::dates::date(d)))
            .unwrap_or(Value::Null),
        DbValue::TimeTime(t) => t
            .map(|t| Value::String(crate::dates::time_of_day(t)))
            .unwrap_or(Value::Null),
        DbValue::TimeDateTime(d) => d
            .map(|d| Value::String(iso(d.assume_utc())))
            .unwrap_or(Value::Null),
        DbValue::TimeDateTimeWithTimeZone(d) => {
            d.map(|d| Value::String(iso(d))).unwrap_or(Value::Null)
        }
        other => Value::String(format!("{other:?}")),
    }
}

/// A column value as the database's JS driver hands it to Sequelize (and so
/// to hooks, methods and the GraphQL output):
///
/// - SQLite (`sqlite3`): DECIMAL and BIGINT are JS numbers (a BIGINT past
///   2^53 loses precision; a DECIMAL loses its scale);
/// - MySQL (`mysql2`, Sequelize's defaults): DECIMAL is text with its scale,
///   BIGINT a JS number;
/// - Postgres (`pg`): DECIMAL and BIGINT are text, exact.
pub fn driver_value(backend: Backend, data_type: &str, v: Value) -> Value {
    use Backend::*;
    match (backend, data_type, v) {
        (Sqlite, "DECIMAL", Value::String(s)) => match s.parse::<f64>() {
            Ok(f) => crate::js_number(f),
            Err(_) => Value::String(s),
        },
        (Sqlite | MySql, "BIGINT", Value::Number(n)) => match n.as_i64() {
            Some(i) => crate::js_number(i as f64),
            None => Value::Number(n),
        },
        (Postgres, "BIGINT", Value::Number(n)) => Value::String(n.to_string()),
        // GeoJSON as Sequelize returned it (`type`, `coordinates`, `crs`)
        (_, "GEOMETRY", v) => crate::geometry::normalize(v),
        (_, _, v) => v,
    }
}

/// The column type a gqlize (Sequelize) data type is stored as: the inverse
/// of [`data_type`], for models without a typed entity.
pub fn column_type(t: &DataType) -> ColumnType {
    let arg = |i: usize| t.args.get(i).and_then(Value::as_u64).map(|n| n as u32);
    match t.name.to_ascii_uppercase().as_str() {
        "CHAR" => ColumnType::Char(arg(0)),
        "STRING" | "CITEXT" => match arg(0) {
            Some(n) => ColumnType::String(StringLen::N(n)),
            None => ColumnType::String(StringLen::None),
        },
        "TEXT" | "TSVECTOR" => ColumnType::Text,
        "TINYINT" => ColumnType::TinyInteger,
        "SMALLINT" => ColumnType::SmallInteger,
        "INTEGER" | "MEDIUMINT" => ColumnType::Integer,
        "BIGINT" => ColumnType::BigInteger,
        "FLOAT" | "REAL" => ColumnType::Float,
        "DOUBLE" => ColumnType::Double,
        "DECIMAL" | "NUMERIC" => ColumnType::Decimal(match (arg(0), arg(1)) {
            (Some(p), Some(s)) => Some((p, s)),
            _ => None,
        }),
        "DATE" => ColumnType::DateTime,
        "DATEONLY" => ColumnType::Date,
        "TIME" => ColumnType::Time,
        "BOOLEAN" => ColumnType::Boolean,
        "JSON" | "JSONB" => ColumnType::Json,
        "UUID" | "UUIDV1" | "UUIDV4" => ColumnType::Uuid,
        "BLOB" => ColumnType::Blob,
        // a PostGIS column (`geometry(Point,3857)`); a bad declaration is
        // refused by `Registry::new`, so plain `geometry` here
        "GEOMETRY" => match crate::geometry::Geometry::from_data_type(t) {
            Some(Ok(g)) => g.column_type(),
            _ => ColumnType::custom("geometry"),
        },
        _ => ColumnType::Text,
    }
}

/// SQL `NULL` as a value of column type `t`.
pub fn null_of(t: &ColumnType) -> DbValue {
    match t {
        ColumnType::Boolean => DbValue::Bool(None),
        ColumnType::TinyInteger => DbValue::TinyInt(None),
        ColumnType::SmallInteger => DbValue::SmallInt(None),
        ColumnType::Integer => DbValue::Int(None),
        ColumnType::BigInteger => DbValue::BigInt(None),
        ColumnType::TinyUnsigned => DbValue::TinyUnsigned(None),
        ColumnType::SmallUnsigned => DbValue::SmallUnsigned(None),
        ColumnType::Unsigned => DbValue::Unsigned(None),
        ColumnType::BigUnsigned => DbValue::BigUnsigned(None),
        ColumnType::Float => DbValue::Float(None),
        ColumnType::Double => DbValue::Double(None),
        ColumnType::Decimal(_) | ColumnType::Money(_) => DbValue::Decimal(None),
        ColumnType::Json | ColumnType::JsonBinary => DbValue::Json(None),
        ColumnType::Uuid => DbValue::Uuid(None),
        ColumnType::DateTime | ColumnType::Timestamp => DbValue::TimeDateTime(None),
        ColumnType::TimestampWithTimeZone => DbValue::TimeDateTimeWithTimeZone(None),
        ColumnType::Date => DbValue::TimeDate(None),
        ColumnType::Time => DbValue::TimeTime(None),
        ColumnType::Binary(_) | ColumnType::VarBinary(_) | ColumnType::Blob => DbValue::Bytes(None),
        _ => DbValue::String(None),
    }
}
