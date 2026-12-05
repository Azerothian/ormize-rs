//! SeaORM column types and values ↔ gqlize data types and JSON.

use sea_orm::sea_query::{ColumnType, StringLen};
use sea_orm::{DbErr, Value as DbValue};
use serde_json::Value;

use crate::definition::DataType;

/// The gqlize (Sequelize) data type a SeaORM column type corresponds to. It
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
        _ => named("STRING"),
    }
}

fn bad(t: &ColumnType, v: &Value) -> DbErr {
    DbErr::Type(format!("cannot store {v} in a {t:?} column"))
}

/// A JSON value as the SeaORM value a column of type `t` takes.
pub fn to_db_value(t: &ColumnType, v: &Value) -> Result<DbValue, DbErr> {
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
        ColumnType::DateTime | ColumnType::Timestamp => DbValue::ChronoDateTime(if null {
            None
        } else {
            Some(
                parse_datetime(&text().ok_or_else(|| bad(t, v))?)
                    .ok_or_else(|| bad(t, v))?
                    .naive_utc(),
            )
        }),
        ColumnType::TimestampWithTimeZone => DbValue::ChronoDateTimeUtc(if null {
            None
        } else {
            Some(parse_datetime(&text().ok_or_else(|| bad(t, v))?).ok_or_else(|| bad(t, v))?)
        }),
        ColumnType::Date => DbValue::ChronoDate(if null {
            None
        } else {
            Some(
                chrono::NaiveDate::parse_from_str(&text().ok_or_else(|| bad(t, v))?, "%Y-%m-%d")
                    .map_err(|_| bad(t, v))?,
            )
        }),
        ColumnType::Binary(_) | ColumnType::VarBinary(_) | ColumnType::Blob => {
            DbValue::Bytes(text().map(|s| s.into_bytes()))
        }
        _ => DbValue::String(text()),
    })
}

/// Parse a date-time as JavaScript's `new Date(string)` would accept it.
pub fn parse_datetime(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.with_timezone(&Utc));
    }
    for f in ["%Y-%m-%d %H:%M:%S%.f %:z", "%Y-%m-%d %H:%M:%S%.f%:z"] {
        if let Ok(d) = DateTime::parse_from_str(s, f) {
            return Some(d.with_timezone(&Utc));
        }
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(d) = NaiveDateTime::parse_from_str(s, f) {
            return Some(d.and_utc());
        }
    }
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|d| d.and_utc())
}

/// `Date#toISOString()`.
pub fn iso(d: &chrono::DateTime<chrono::Utc>) -> String {
    d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// A SeaORM value as JSON (what Sequelize would have handed gqlize).
pub fn from_db_value(v: DbValue) -> Value {
    match v {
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
        DbValue::ChronoDate(d) => d
            .map(|d| Value::String(d.format("%Y-%m-%d").to_string()))
            .unwrap_or(Value::Null),
        DbValue::ChronoTime(t) => t
            .map(|t| Value::String(t.format("%H:%M:%S").to_string()))
            .unwrap_or(Value::Null),
        DbValue::ChronoDateTime(d) => d
            .map(|d| Value::String(iso(&d.and_utc())))
            .unwrap_or(Value::Null),
        DbValue::ChronoDateTimeUtc(d) => d.map(|d| Value::String(iso(&d))).unwrap_or(Value::Null),
        DbValue::ChronoDateTimeLocal(d) => d
            .map(|d| Value::String(iso(&d.to_utc())))
            .unwrap_or(Value::Null),
        DbValue::ChronoDateTimeWithTimeZone(d) => d
            .map(|d| Value::String(iso(&d.to_utc())))
            .unwrap_or(Value::Null),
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
pub fn driver_value(backend: sea_orm::DbBackend, data_type: &str, v: Value) -> Value {
    use sea_orm::DatabaseBackend::*;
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
        (_, _, v) => v,
    }
}
