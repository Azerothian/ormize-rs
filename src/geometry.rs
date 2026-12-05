//! PostGIS geometry columns (Postgres only), read and written as GeoJSON.
//!
//! A column is a geometry column when its gqlize type is `GEOMETRY`
//! (Sequelize's `GEOMETRY(kind, srid)`: `["GEOMETRY", "POINT", 3857]`) or,
//! on a SeaORM entity, its column type is `ColumnType::Custom` naming a
//! PostGIS type (`geometry`, `geometry(Point)`, `geometry(Point, 3857)`).
//!
//! - DDL emits the PostGIS type (`geometry(Point,3857)`); the database needs
//!   `CREATE EXTENSION postgis` first (the app's migration creates it).
//! - Writes bind the GeoJSON text: `ST_SetSRID(ST_GeomFromGeoJSON($1),
//!   <srid>)` with the column's SRID (`ST_GeomFromGeoJSON($1)` alone when the
//!   column declares none).
//! - Reads select `ST_AsGeoJSON(col, 15, 2)::json`: the GeoJSON with its
//!   short `crs` (`EPSG:<srid>`), which [`normalize`] puts in the order
//!   Sequelize returned it (`type`, `coordinates`, `crs`).
//! - Filters take only null checks and `withinDistance` ([`within`]);
//!   ordering by a geometry column is refused.
//!
//! Any other backend refuses geometry columns ([`require_postgres`],
//! [`crate::Registry::check_backend`]).

use sea_query::{ColumnType, Expr, TableCreateStatement};
use serde_json::{Map, Value};

use crate::adapter::Backend;
use crate::definition::DataType;
use crate::OrmError;

/// The geometry kinds PostGIS knows (`Point`, ...), as PostGIS spells them.
const KINDS: &[&str] = &[
    "Geometry",
    "Point",
    "LineString",
    "Polygon",
    "MultiPoint",
    "MultiLineString",
    "MultiPolygon",
    "GeometryCollection",
];

/// A geometry column's declaration: its kind and SRID, both optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Geometry {
    /// PostGIS spelling (`Point`, `MultiPolygon`, `PointZ`, ...); `None` is
    /// any geometry.
    pub kind: Option<String>,
    /// The spatial reference id (`3857`); `None` keeps what the value says.
    pub srid: Option<i32>,
}

impl Geometry {
    /// A geometry of `kind` (any case: `"POINT"`, `"point"`, `"PointZ"`)
    /// with `srid`. Fails on a kind PostGIS does not know.
    pub fn new(kind: Option<&str>, srid: Option<i32>) -> Result<Self, String> {
        let kind = match kind {
            None => None,
            Some(k) => Some(canonical_kind(k).ok_or_else(|| {
                format!("`{k}` is not a PostGIS geometry kind (Point, LineString, Polygon, ...)")
            })?),
        };
        if srid.is_some_and(|s| s < 0) {
            return Err(format!("bad SRID {}", srid.unwrap_or_default()));
        }
        Ok(Geometry { kind, srid })
    }

    /// `geometry(Point, srid)`.
    pub fn point(srid: i32) -> Self {
        Geometry {
            kind: Some("Point".into()),
            srid: Some(srid),
        }
    }

    /// The gqlize data type: `["GEOMETRY", "POINT", 3857]`, `["GEOMETRY",
    /// "POINT"]` or `"GEOMETRY"`.
    pub fn data_type(&self) -> DataType {
        let mut args = Vec::new();
        if self.kind.is_some() || self.srid.is_some() {
            args.push(Value::String(
                self.kind
                    .as_deref()
                    .unwrap_or("Geometry")
                    .to_ascii_uppercase(),
            ));
        }
        if let Some(s) = self.srid {
            args.push(Value::from(s));
        }
        DataType {
            name: "GEOMETRY".into(),
            args,
        }
    }

    /// The declaration a `GEOMETRY` data type makes: `None` for another
    /// type, `Some(Err)` for a bad kind or SRID.
    pub fn from_data_type(t: &DataType) -> Option<Result<Self, String>> {
        if !t.name.eq_ignore_ascii_case("GEOMETRY") {
            return None;
        }
        let kind = match t.args.first() {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(other) => return Some(Err(format!("bad GEOMETRY kind {other}"))),
        };
        let srid = match t.args.get(1) {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_i64().and_then(|n| i32::try_from(n).ok()) {
                Some(n) => Some(n),
                None => return Some(Err(format!("bad GEOMETRY SRID {v}"))),
            },
        };
        Some(Geometry::new(kind, srid))
    }

    /// The PostGIS column type: `geometry(Point,3857)`, `geometry(Point)`,
    /// `geometry`.
    pub fn sql_type(&self) -> String {
        match (&self.kind, self.srid) {
            (None, None) => "geometry".into(),
            (k, None) => format!("geometry({})", k.as_deref().unwrap_or("Geometry")),
            (k, Some(s)) => format!("geometry({},{s})", k.as_deref().unwrap_or("Geometry")),
        }
    }

    /// The sea-query column type (`ColumnType::Custom`) DDL emits.
    pub fn column_type(&self) -> ColumnType {
        ColumnType::custom(self.sql_type())
    }

    /// The declaration a column type makes (a `Custom` PostGIS type).
    pub fn from_column_type(t: &ColumnType) -> Option<Self> {
        match t {
            ColumnType::Custom(name) => Geometry::parse_sql(&name.to_string()),
            _ => None,
        }
    }

    /// `geometry`, `geometry(Point)`, `geometry(Point, 3857)` (any case and
    /// spacing; a schema prefix like `public.` is allowed).
    pub fn parse_sql(s: &str) -> Option<Self> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        let lower = s.to_ascii_lowercase();
        let rest = lower
            .strip_prefix("public.")
            .unwrap_or(&lower)
            .strip_prefix("geometry")?;
        if rest.is_empty() {
            return Some(Geometry {
                kind: None,
                srid: None,
            });
        }
        let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
        let mut parts = inner.split(',');
        let kind = parts.next().filter(|k| !k.is_empty())?;
        let srid = match parts.next() {
            None => None,
            Some(n) => Some(n.parse::<i32>().ok()?),
        };
        if parts.next().is_some() {
            return None;
        }
        Geometry::new(Some(kind), srid).ok()
    }

    /// The read expression for `column`: its GeoJSON with a short `crs`.
    pub fn select(&self, column: Expr) -> Expr {
        Expr::cust_with_exprs("ST_AsGeoJSON($1, 15, 2)::json", [column])
    }

    /// The value to write for a GeoJSON input (`null` writes `NULL`).
    pub fn write(&self, v: &Value) -> Result<Expr, OrmError> {
        let text = match geojson_input(v, self.srid.is_some())? {
            Some(g) => Value::Object(g).to_string(),
            None => return Ok(Expr::cust("NULL")),
        };
        Ok(self.geom_expr(Expr::val(text)))
    }

    fn geom_expr(&self, text: Expr) -> Expr {
        match self.srid {
            Some(srid) => Expr::cust_with_exprs(
                format!("ST_SetSRID(ST_GeomFromGeoJSON(CAST($1 AS text)), {srid})"),
                [text],
            ),
            None => Expr::cust_with_exprs("ST_GeomFromGeoJSON(CAST($1 AS text))", [text]),
        }
    }

    /// `withinDistance: {geometry, distance}`: `ST_DWithin(column, geometry,
    /// distance)`, the distance in the SRID's units (metres for 3857).
    pub fn within(&self, column: Expr, v: &Value) -> Result<Expr, OrmError> {
        let bad = || {
            OrmError::msg(format!(
                "withinDistance takes {{geometry, distance}}, not {v}"
            ))
        };
        let o = v.as_object().ok_or_else(bad)?;
        let g = o.get("geometry").ok_or_else(bad)?;
        let g = geojson_input(g, self.srid.is_some())?.ok_or_else(bad)?;
        let distance = match o.get("distance") {
            Some(Value::Number(n)) => n.as_f64(),
            Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
            _ => None,
        }
        .filter(|d| d.is_finite() && *d >= 0.0)
        .ok_or_else(bad)?;
        let point = self.geom_expr(Expr::val(Value::Object(g).to_string()));
        Ok(Expr::cust_with_exprs(
            "ST_DWithin($1, $2, $3)",
            [column, point, Expr::val(distance)],
        ))
    }
}

fn canonical_kind(k: &str) -> Option<String> {
    let upper = k.to_ascii_uppercase();
    for suffix in ["ZM", "Z", "M", ""] {
        let Some(base) = upper.strip_suffix(suffix) else {
            continue;
        };
        if let Some(found) = KINDS.iter().find(|x| x.to_ascii_uppercase() == base) {
            return Some(format!("{found}{suffix}"));
        }
    }
    None
}

/// A GeoJSON input as an object (`None` for `null`): an object with a
/// string `type`, or text holding one. With `drop_crs` its `crs` goes (the
/// column's SRID wins over it).
fn geojson_input(v: &Value, drop_crs: bool) -> Result<Option<Map<String, Value>>, OrmError> {
    let bad = || {
        OrmError::msg(format!(
            "cannot store {v} in a geometry column: not GeoJSON"
        ))
    };
    let mut o = match v {
        Value::Null => return Ok(None),
        Value::Object(o) => o.clone(),
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(o)) => o,
            _ => return Err(bad()),
        },
        _ => return Err(bad()),
    };
    if !o.get("type").is_some_and(Value::is_string) {
        return Err(bad());
    }
    if drop_crs {
        o.remove("crs");
    }
    Ok(Some(o))
}

/// A GeoJSON value read from the database, keys in the order Sequelize
/// returned them: `type` first, `crs` last, the rest in between.
pub fn normalize(v: Value) -> Value {
    let Value::Object(mut o) = v else {
        return v;
    };
    let mut out = Map::new();
    if let Some(t) = o.shift_remove("type") {
        out.insert("type".into(), t);
    }
    let crs = o.shift_remove("crs");
    out.extend(o);
    if let Some(c) = crs {
        out.insert("crs".into(), c);
    }
    Value::Object(out)
}

/// The type to decode a geometry column's read expression as (`Json`); any
/// other column type as it is.
pub fn decode_type(t: &ColumnType) -> ColumnType {
    if Geometry::from_column_type(t).is_some() {
        ColumnType::Json
    } else {
        t.clone()
    }
}

fn refuse(table: &str, column: &str, backend: Backend) -> OrmError {
    OrmError::msg(format!(
        "`{table}.{column}` is a PostGIS geometry column: geometry columns need Postgres, not {}",
        backend_name(backend)
    ))
}

pub(crate) fn backend_name(backend: Backend) -> &'static str {
    match backend {
        Backend::Sqlite => "SQLite",
        Backend::MySql => "MySQL",
        Backend::Postgres => "Postgres",
    }
}

/// Refuse a non-Postgres backend for a table with geometry columns
/// (`columns`: name and column type).
pub fn require_postgres<'c>(
    table: &str,
    mut columns: impl Iterator<Item = (&'c str, &'c ColumnType)>,
    backend: Backend,
) -> Result<(), OrmError> {
    if backend == Backend::Postgres {
        return Ok(());
    }
    match columns.find(|(_, t)| Geometry::from_column_type(t).is_some()) {
        Some((c, _)) => Err(refuse(table, c, backend)),
        None => Ok(()),
    }
}

/// Refuse a `CREATE TABLE` with geometry columns on a backend other than
/// Postgres.
pub fn check_create(t: &TableCreateStatement, backend: Backend) -> Result<(), OrmError> {
    if backend == Backend::Postgres {
        return Ok(());
    }
    let table = match t.get_table_name() {
        Some(sea_query::TableRef::Table(name, _)) => name.1.to_string(),
        _ => String::new(),
    };
    for c in t.get_columns() {
        if c.get_column_type()
            .is_some_and(|ty| Geometry::from_column_type(ty).is_some())
        {
            return Err(refuse(&table, &c.get_column_name(), backend));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn declarations() {
        let p = Geometry::point(3857);
        assert_eq!(p.sql_type(), "geometry(Point,3857)");
        assert_eq!(
            serde_json::to_value(p.data_type()).unwrap(),
            json!(["GEOMETRY", "POINT", 3857])
        );
        let dt: DataType = serde_json::from_value(json!(["GEOMETRY", "point", 3857])).unwrap();
        assert_eq!(Geometry::from_data_type(&dt), Some(Ok(p.clone())));
        assert_eq!(
            Geometry::parse_sql("geometry(Point, 3857)"),
            Some(p.clone())
        );
        assert_eq!(Geometry::parse_sql("GEOMETRY(POINT,3857)"), Some(p.clone()));
        assert_eq!(Geometry::from_column_type(&p.column_type()), Some(p));
        assert_eq!(
            Geometry::parse_sql("geometry"),
            Some(Geometry {
                kind: None,
                srid: None
            })
        );
        assert_eq!(
            Geometry::parse_sql("geometry(polygonz)").and_then(|g| g.kind),
            Some("PolygonZ".into())
        );
        assert_eq!(Geometry::parse_sql("geography(Point,4326)"), None);
        assert_eq!(Geometry::parse_sql("geometry(Blob,1)"), None);
        assert_eq!(Geometry::from_data_type(&DataType::new("STRING")), None);
        assert_eq!(
            Geometry::from_data_type(&DataType::new("GEOMETRY")).map(|r| r.is_ok()),
            Some(true)
        );
        let bad: DataType = serde_json::from_value(json!(["GEOMETRY", "CIRCLE"])).unwrap();
        assert!(matches!(Geometry::from_data_type(&bad), Some(Err(_))));
        let srid_only = Geometry::new(None, Some(4326)).unwrap();
        assert_eq!(srid_only.sql_type(), "geometry(Geometry,4326)");
    }

    #[test]
    fn statements() {
        let p = Geometry::point(3857);
        let q = sea_query::Query::select()
            .expr(p.select(Expr::col(sea_query::Alias::new("position"))))
            .expr(
                p.write(&json!({"type": "Point", "coordinates": [1, 2], "crs": {"type": "name"}}))
                    .unwrap(),
            )
            .expr(p.write(&Value::Null).unwrap())
            .to_owned();
        assert_eq!(
            q.to_string(sea_query::PostgresQueryBuilder),
            r#"SELECT ST_AsGeoJSON("position", 15, 2)::json, ST_SetSRID(ST_GeomFromGeoJSON(CAST('{"type":"Point","coordinates":[1,2]}' AS text)), 3857), NULL"#
        );
        let w = p
            .within(
                Expr::col(sea_query::Alias::new("position")),
                &json!({"geometry": {"type": "Point", "coordinates": [0, 0]}, "distance": 250}),
            )
            .unwrap();
        let q = sea_query::Query::select().expr(w).to_owned();
        assert_eq!(
            q.to_string(sea_query::PostgresQueryBuilder),
            r#"SELECT ST_DWithin("position", ST_SetSRID(ST_GeomFromGeoJSON(CAST('{"type":"Point","coordinates":[0,0]}' AS text)), 3857), 250)"#
        );
        assert!(p.write(&json!(5)).is_err());
        assert!(p.write(&json!({"coordinates": [1, 2]})).is_err());
        assert!(p
            .write(&json!("{\"type\":\"Point\",\"coordinates\":[1,2]}"))
            .is_ok());
        assert!(p
            .within(
                Expr::col(sea_query::Alias::new("p")),
                &json!({"distance": 1})
            )
            .is_err());
    }

    #[test]
    fn normalized_order() {
        let read = json!({"crs": {"type": "name", "properties": {"name": "EPSG:3857"}}, "type": "Point", "coordinates": [1.5, 2]});
        assert_eq!(
            serde_json::to_string(&normalize(read)).unwrap(),
            r#"{"type":"Point","coordinates":[1.5,2],"crs":{"type":"name","properties":{"name":"EPSG:3857"}}}"#
        );
    }

    #[test]
    fn other_backends_refused() {
        let ty = Geometry::point(3857).column_type();
        let cols = [("id", &ColumnType::Integer), ("position", &ty)];
        assert!(require_postgres("Locations", cols.iter().copied(), Backend::Postgres).is_ok());
        let e = require_postgres("Locations", cols.iter().copied(), Backend::Sqlite).unwrap_err();
        assert_eq!(
            e.message,
            "`Locations.position` is a PostGIS geometry column: geometry columns need Postgres, not SQLite"
        );
    }
}
