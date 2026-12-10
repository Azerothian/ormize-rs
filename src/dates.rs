//! Dates and times, with the `time` crate: parsing what a client sends,
//! printing what it gets back, and the text SQLite stores.
//!
//! The internal values are `sea_query::Value::TimeDate` (`time::Date`),
//! `TimeTime` (`time::Time`), `TimeDateTime` (`time::PrimitiveDateTime`, a
//! `timestamp`, read as UTC) and `TimeDateTimeWithTimeZone`
//! (`time::OffsetDateTime`, a `timestamptz`, always at UTC). With the
//! `chrono` feature, chrono values are accepted too ([`canonical`] turns them
//! into these) and offered to SeaORM entities whose fields are chrono types
//! ([`crate::convert::flavours`]).
//!
//! SQLite has no date type: it stores text, and compares it as text. The
//! text written is the one ormize wrote when its dates were chrono values
//! ([`sqlite_text`]), so a database written before keeps filtering and
//! sorting the same.

use sea_query::Value as DbValue;
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// Parse a date-time as JavaScript's `new Date(string)` would accept it:
/// `2024-03-01`, `2024-03-01T10:00:00`, `2024-03-01 10:00:00.250`, any of
/// those with `Z` or an offset (`+10:00`, `+1000`, `+10`, after a space or
/// not). A value without an offset is UTC.
pub fn parse_datetime(s: &str) -> Option<OffsetDateTime> {
    let s = s.trim();
    let (date, rest) = date_prefix(s)?;
    if rest.is_empty() {
        return Some(date.midnight().assume_utc());
    }
    let rest = rest.strip_prefix(['T', 't', ' '])?;
    let (time, rest) = time_prefix(rest, true)?;
    let offset = offset(rest.strip_prefix(' ').unwrap_or(rest))?;
    Some(
        PrimitiveDateTime::new(date, time)
            .assume_offset(offset)
            .to_offset(UtcOffset::UTC),
    )
}

/// A `DATEONLY` value: `2024-02-29`, or the date part of a date-time
/// (`2024-02-29T10:00:00Z`, as written).
pub fn parse_date(s: &str) -> Option<Date> {
    let (d, rest) = date_prefix(s)?;
    (rest.is_empty() || rest.starts_with(['T', ' '])).then_some(d)
}

/// A `TIME` value: `09:30`, `09:30:00` or `09:30:00.250`.
pub fn parse_time(s: &str) -> Option<Time> {
    match time_prefix(s, false)? {
        (t, "") => Some(t),
        _ => None,
    }
}

/// `YYYY-MM-DD` at the start of `s`, and what follows it.
fn date_prefix(s: &str) -> Option<(Date, &str)> {
    let (y, rest) = digits(s, 4, 4)?;
    let (m, rest) = digits(rest.strip_prefix('-')?, 2, 2)?;
    let (d, rest) = digits(rest.strip_prefix('-')?, 2, 2)?;
    let month = Month::try_from(u8::try_from(m).ok()?).ok()?;
    let date = Date::from_calendar_date(i32::try_from(y).ok()?, month, u8::try_from(d).ok()?);
    Some((date.ok()?, rest))
}

/// `HH:MM`, `HH:MM:SS` or `HH:MM:SS.fff…` at the start of `s` (seconds
/// required when `seconds`), and what follows it.
fn time_prefix(s: &str, seconds: bool) -> Option<(Time, &str)> {
    let (h, rest) = digits(s, 1, 2)?;
    let (m, mut rest) = digits(rest.strip_prefix(':')?, 2, 2)?;
    let mut sec = 0;
    let mut nano = 0;
    match rest.strip_prefix(':') {
        Some(r) => {
            let (x, r) = digits(r, 2, 2)?;
            sec = x;
            rest = r;
            if let Some(r) = rest.strip_prefix(['.', ',']) {
                let n = r.bytes().take_while(u8::is_ascii_digit).count();
                if n == 0 {
                    return None;
                }
                // nanoseconds: the first nine digits, the rest dropped
                let frac = &r[..n.min(9)];
                nano = frac.parse::<u32>().ok()? * 10u32.pow(9 - frac.len() as u32);
                rest = &r[n..];
            }
        }
        None if seconds => return None,
        None => {}
    }
    let t = Time::from_hms_nano(
        u8::try_from(h).ok()?,
        u8::try_from(m).ok()?,
        // a leap second (`23:59:60`) is the last nanosecond before it
        u8::try_from(sec.min(59)).ok()?,
        if sec == 60 { 999_999_999 } else { nano },
    );
    Some((t.ok()?, rest))
}

/// An offset: none (UTC), `Z`, `+HH:MM`, `+HHMM` or `+HH`.
fn offset(s: &str) -> Option<UtcOffset> {
    if s.is_empty() || s == "Z" || s == "z" {
        return Some(UtcOffset::UTC);
    }
    let sign: i8 = match s.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (h, rest) = digits(&s[1..], 2, 2)?;
    let rest = rest.strip_prefix(':').unwrap_or(rest);
    let (m, rest) = if rest.is_empty() {
        (0, rest)
    } else {
        digits(rest, 2, 2)?
    };
    if !rest.is_empty() {
        return None;
    }
    UtcOffset::from_hms(
        sign * i8::try_from(h).ok()?,
        sign * i8::try_from(m).ok()?,
        0,
    )
    .ok()
}

/// `min..=max` ASCII digits at the start of `s`, and what follows.
fn digits(s: &str, min: usize, max: usize) -> Option<(u32, &str)> {
    let n = s.bytes().take(max).take_while(u8::is_ascii_digit).count();
    if n < min {
        return None;
    }
    Some((s[..n].parse().ok()?, &s[n..]))
}

/// `Date#toISOString()`: `2024-03-01T10:00:00.000Z`, milliseconds
/// truncated.
pub fn iso(d: OffsetDateTime) -> String {
    let d = d.to_offset(UtcOffset::UTC);
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        date(d.date()),
        d.hour(),
        d.minute(),
        d.second(),
        d.millisecond()
    )
}

/// `2024-03-01` (a year past 9999 with a sign, as chrono's `%Y` writes it).
pub fn date(d: Date) -> String {
    let y = d.year();
    let year = match y {
        0..=9999 => format!("{y:04}"),
        10000.. => format!("+{y}"),
        _ => format!("-{:04}", -y),
    };
    format!("{year}-{:02}-{:02}", u8::from(d.month()), d.day())
}

/// `09:30:00`, without fractions (a `TIME` read back).
pub fn time_of_day(t: Time) -> String {
    format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
}

/// `.250`, `.250500`, `.250500100` or nothing: chrono's `%.f`.
fn fraction(nano: u32) -> String {
    match nano {
        0 => String::new(),
        n if n % 1_000_000 == 0 => format!(".{:03}", n / 1_000_000),
        n if n % 1_000 == 0 => format!(".{:06}", n / 1_000),
        n => format!(".{n:09}"),
    }
}

/// `09:30:00` or `09:30:00.250`.
fn time_text(t: Time) -> String {
    format!("{}{}", time_of_day(t), fraction(t.nanosecond()))
}

/// `2024-03-01 10:00:00` or with a fraction.
fn naive_text(d: PrimitiveDateTime) -> String {
    format!("{} {}", date(d.date()), time_text(d.time()))
}

/// How an adapter's SQLite driver wrote a `timestamptz` when ormize's dates
/// were chrono values.
#[derive(Clone, Copy, Debug)]
pub enum SqliteStamp {
    /// sqlx (SeaORM): `2024-03-01T10:00:00+00:00`.
    Rfc3339,
    /// Diesel: `2024-03-01 10:00:00+00:00`.
    Spaced,
}

/// A date or time as SQLite text; `None` for any other value. A typed
/// `NULL` is a text `NULL`.
pub fn sqlite_text(v: &DbValue, stamp: SqliteStamp) -> Option<Option<String>> {
    Some(match v {
        DbValue::TimeDate(d) => d.map(date),
        DbValue::TimeTime(t) => t.map(time_text),
        DbValue::TimeDateTime(d) => d.map(naive_text),
        DbValue::TimeDateTimeWithTimeZone(d) => d.map(|d| {
            let d = d.to_offset(UtcOffset::UTC);
            let sep = match stamp {
                SqliteStamp::Rfc3339 => 'T',
                SqliteStamp::Spaced => ' ',
            };
            format!("{}{sep}{}+00:00", date(d.date()), time_text(d.time()))
        }),
        _ => return None,
    })
}

/// The current instant, as a `timestamptz`.
pub fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// The instant a date-time value stands for (a `timestamp` is UTC), or
/// `None` for any other value; `Some(None)` for a `NULL` one.
pub fn instant(v: &DbValue) -> Option<Option<OffsetDateTime>> {
    match canonical(v.clone()) {
        DbValue::TimeDateTimeWithTimeZone(d) => Some(d),
        DbValue::TimeDateTime(d) => Some(d.map(PrimitiveDateTime::assume_utc)),
        _ => None,
    }
}

/// A value with chrono dates turned into `time` ones (with the `chrono`
/// feature; otherwise the value itself). A time-zone-aware date-time is
/// the same instant at UTC.
pub fn canonical(v: DbValue) -> DbValue {
    #[cfg(feature = "chrono")]
    {
        chrono_compat::to_time(v)
    }
    #[cfg(not(feature = "chrono"))]
    {
        v
    }
}

#[cfg(feature = "chrono")]
pub(crate) mod chrono_compat {
    //! chrono values, with the `chrono` feature.

    use chrono::{Datelike, Timelike};
    use sea_query::Value as DbValue;
    use time::{Date, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

    fn date(d: chrono::NaiveDate) -> Option<Date> {
        Date::from_ordinal_date(d.year(), u16::try_from(d.ordinal()).ok()?).ok()
    }

    fn time(t: chrono::NaiveTime) -> Option<Time> {
        Time::from_hms_nano(
            t.hour() as u8,
            t.minute() as u8,
            t.second() as u8,
            // chrono's leap second
            t.nanosecond().min(999_999_999),
        )
        .ok()
    }

    fn naive(d: chrono::NaiveDateTime) -> Option<PrimitiveDateTime> {
        Some(PrimitiveDateTime::new(date(d.date())?, time(d.time())?))
    }

    /// chrono dates as `time` ones; any other value as it is.
    pub fn to_time(v: DbValue) -> DbValue {
        let utc = |d: Option<chrono::NaiveDateTime>| {
            DbValue::TimeDateTimeWithTimeZone(d.and_then(naive).map(PrimitiveDateTime::assume_utc))
        };
        match v {
            DbValue::ChronoDate(d) => DbValue::TimeDate(d.and_then(date)),
            DbValue::ChronoTime(t) => DbValue::TimeTime(t.and_then(time)),
            DbValue::ChronoDateTime(d) => DbValue::TimeDateTime(d.and_then(naive)),
            DbValue::ChronoDateTimeUtc(d) => utc(d.map(|d| d.naive_utc())),
            DbValue::ChronoDateTimeLocal(d) => utc(d.map(|d| d.naive_utc())),
            DbValue::ChronoDateTimeWithTimeZone(d) => utc(d.map(|d| d.naive_utc())),
            DbValue::TimeDateTimeWithTimeZone(d) => {
                DbValue::TimeDateTimeWithTimeZone(d.map(|d| d.to_offset(UtcOffset::UTC)))
            }
            other => other,
        }
    }

    /// An instant in each chrono date-time type SeaORM maps a timestamp
    /// column to.
    pub fn flavours(d: Option<OffsetDateTime>) -> Vec<DbValue> {
        use chrono::{FixedOffset, Local, TimeZone, Utc};
        let d: Option<chrono::DateTime<Utc>> = d.and_then(|d| {
            Utc.timestamp_opt(d.unix_timestamp(), d.nanosecond())
                .single()
        });
        let utc = FixedOffset::east_opt(0).expect("UTC");
        vec![
            DbValue::ChronoDateTimeWithTimeZone(d.map(|d| d.with_timezone(&utc))),
            DbValue::ChronoDateTimeUtc(d),
            DbValue::ChronoDateTime(d.map(|d| d.naive_utc())),
            DbValue::ChronoDateTimeLocal(d.map(|d| d.with_timezone(&Local))),
        ]
    }

    /// A chrono date or time of a `time` one (`DATEONLY`, `TIME`).
    pub fn of_plain(v: &DbValue) -> Option<DbValue> {
        match v {
            DbValue::TimeDate(d) => {
                Some(DbValue::ChronoDate(d.and_then(|d| {
                    chrono::NaiveDate::from_yo_opt(d.year(), u32::from(d.ordinal()))
                })))
            }
            DbValue::TimeTime(t) => Some(DbValue::ChronoTime(t.and_then(|t| {
                chrono::NaiveTime::from_hms_nano_opt(
                    u32::from(t.hour()),
                    u32::from(t.minute()),
                    u32::from(t.second()),
                    t.nanosecond(),
                )
            }))),
            _ => None,
        }
    }

    /// Whether a chrono value is `NULL`; `None` for any other value.
    pub fn is_null(v: &DbValue) -> Option<bool> {
        Some(match v {
            DbValue::ChronoDate(x) => x.is_none(),
            DbValue::ChronoTime(x) => x.is_none(),
            DbValue::ChronoDateTime(x) => x.is_none(),
            DbValue::ChronoDateTimeUtc(x) => x.is_none(),
            DbValue::ChronoDateTimeLocal(x) => x.is_none(),
            DbValue::ChronoDateTimeWithTimeZone(x) => x.is_none(),
            _ => return None,
        })
    }

    /// Every chrono `NULL` SeaORM may want.
    pub fn nulls() -> Vec<DbValue> {
        vec![
            DbValue::ChronoDate(None),
            DbValue::ChronoTime(None),
            DbValue::ChronoDateTime(None),
            DbValue::ChronoDateTimeUtc(None),
            DbValue::ChronoDateTimeLocal(None),
            DbValue::ChronoDateTimeWithTimeZone(None),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<String> {
        parse_datetime(s).map(iso)
    }

    #[test]
    fn parses_what_javascript_dates_accept() {
        let z = Some("2024-03-01T00:00:00.000Z".to_string());
        for s in [
            "2024-03-01",
            "2024-03-01T00:00:00Z",
            "2024-03-01T00:00:00.000Z",
            "2024-03-01T10:00:00+10:00",
            "2024-03-01T10:00:00+1000",
            "2024-03-01 10:00:00 +10:00",
            "2024-03-01 10:00:00+10:00",
            "2024-03-01T00:00:00",
            "2024-03-01 00:00:00",
            "2024-02-29T14:00:00.000-10:00",
        ] {
            assert_eq!(p(s), z, "{s}");
        }
        assert_eq!(
            p("2024-03-01T00:00:00.123456789Z").as_deref(),
            Some("2024-03-01T00:00:00.123Z")
        );
        for bad in [
            "soon",
            "2024-13-01",
            "2024-02-30",
            "2024-03-01T10:00",
            "2024-03-01T25:00:00Z",
            "2024-03-01T10:00:00+10:00x",
            "2024-03-01x",
        ] {
            assert_eq!(p(bad), None, "{bad}");
        }
    }

    #[test]
    fn dates_and_times() {
        assert_eq!(
            parse_date("2024-02-29").map(date).as_deref(),
            Some("2024-02-29")
        );
        assert_eq!(
            parse_date("2024-02-29T23:00:00Z").map(date).as_deref(),
            Some("2024-02-29")
        );
        assert_eq!(parse_date("2024-02-29x"), None);
        assert_eq!(
            parse_time("09:30").map(time_text).as_deref(),
            Some("09:30:00")
        );
        assert_eq!(
            parse_time("09:30:00.25").map(time_text).as_deref(),
            Some("09:30:00.250")
        );
        assert_eq!(parse_time("09:30:00x"), None);
    }

    #[test]
    fn sqlite_text_is_what_chrono_wrote() {
        let d = parse_datetime("2024-03-01T10:00:00.5+10:00").unwrap();
        let naive = PrimitiveDateTime::new(d.date(), d.time());
        let t = |v: DbValue, s| sqlite_text(&v, s).unwrap();
        assert_eq!(
            t(
                DbValue::TimeDateTimeWithTimeZone(Some(d)),
                SqliteStamp::Rfc3339
            )
            .as_deref(),
            Some("2024-03-01T00:00:00.500+00:00")
        );
        assert_eq!(
            t(
                DbValue::TimeDateTimeWithTimeZone(Some(d)),
                SqliteStamp::Spaced
            )
            .as_deref(),
            Some("2024-03-01 00:00:00.500+00:00")
        );
        assert_eq!(
            t(DbValue::TimeDateTime(Some(naive)), SqliteStamp::Rfc3339).as_deref(),
            Some("2024-03-01 00:00:00.500")
        );
        assert_eq!(
            t(DbValue::TimeTime(parse_time("09:30")), SqliteStamp::Spaced).as_deref(),
            Some("09:30:00")
        );
        assert_eq!(
            t(DbValue::TimeDate(None), SqliteStamp::Spaced),
            None,
            "a typed NULL"
        );
        assert_eq!(
            sqlite_text(&DbValue::Int(Some(1)), SqliteStamp::Spaced),
            None
        );
    }
}
