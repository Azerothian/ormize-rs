//! Diesel `table!`s as gqlize model definitions.
//!
//! ```ignore
//! diesel::table! { items (id) { id -> Integer, name -> Text, created_at -> Timestamp, updated_at -> Timestamp } }
//!
//! let mut item = ormize::adapter::diesel::model::<items::table>("Item");
//! item.relationships.push(/* hasMany tasks, ... */);
//! let registry = ormize::Registry::new(vec![item, /* ... */])?;
//! ```
//!
//! Each column becomes a field named in camelCase (`item_id` → `itemId`),
//! stored in its column (`field`), typed from its Diesel SQL type, nullable
//! when `Nullable<_>`. A single integer primary key is auto-incremented.
//! `created_at` + `updated_at` turn gqlize timestamps on (and `deleted_at`
//! makes the model paranoid). Everything else (relationships, comments,
//! options) is a plain [`Definition`] to edit.

use ::diesel::sql_types as st;
use ::diesel::{Column, Expression, Table};
use indexmap::IndexMap;

use crate::definition::{DataType, Definition, FieldDefinition};
use crate::entity::camel_case;

/// A Diesel SQL type's gqlize data type.
pub trait DieselType {
    fn data_type() -> DataType;
    const NULLABLE: bool = false;
}

macro_rules! diesel_type {
    ($($t:ty => $name:literal),* $(,)?) => {
        $(impl DieselType for $t {
            fn data_type() -> DataType {
                DataType::new($name)
            }
        })*
    };
}

diesel_type! {
    st::Bool => "BOOLEAN",
    st::TinyInt => "TINYINT",
    st::SmallInt => "SMALLINT",
    st::Integer => "INTEGER",
    st::BigInt => "BIGINT",
    st::Float => "FLOAT",
    st::Double => "DOUBLE",
    st::Numeric => "DECIMAL",
    st::Text => "STRING",
    st::Binary => "BLOB",
    st::Date => "DATEONLY",
    st::Time => "TIME",
    st::Timestamp => "DATE",
    st::Json => "JSON",
}

#[cfg(feature = "sqlite")]
diesel_type! { st::TimestamptzSqlite => "DATE" }

#[cfg(feature = "postgres")]
diesel_type! {
    st::Timestamptz => "DATE",
    st::Jsonb => "JSON",
    st::Uuid => "UUID",
}

#[cfg(feature = "mysql")]
diesel_type! { st::Datetime => "DATE" }

impl<T: DieselType + st::SqlType> DieselType for st::Nullable<T> {
    fn data_type() -> DataType {
        T::data_type()
    }
    const NULLABLE: bool = true;
}

#[cfg(feature = "mysql")]
impl<T: DieselType> DieselType for st::Unsigned<T> {
    fn data_type() -> DataType {
        T::data_type()
    }
    const NULLABLE: bool = T::NULLABLE;
}

/// One column: name, data type, nullable.
pub type ColumnInfo = (&'static str, DataType, bool);

/// A Diesel column, or a tuple of them (a table's `AllColumns`).
pub trait DieselColumns {
    fn columns() -> Vec<ColumnInfo>;
}

/// One column (the impls for tuples of columns are generated below).
pub trait DieselColumn {
    fn info() -> ColumnInfo;
}

impl<C> DieselColumn for C
where
    C: Column + Expression,
    <C as Expression>::SqlType: DieselType,
{
    fn info() -> ColumnInfo {
        (
            C::NAME,
            <<C as Expression>::SqlType as DieselType>::data_type(),
            <<C as Expression>::SqlType as DieselType>::NULLABLE,
        )
    }
}

macro_rules! tuple_columns {
    ($($c:ident),+) => {
        impl<$($c: DieselColumn),+> DieselColumns for ($($c,)+) {
            fn columns() -> Vec<ColumnInfo> {
                vec![$($c::info()),+]
            }
        }
    };
}

tuple_columns!(A);
tuple_columns!(A, B);
tuple_columns!(A, B, C);
tuple_columns!(A, B, C, D);
tuple_columns!(A, B, C, D, E);
tuple_columns!(A, B, C, D, E, F);
tuple_columns!(A, B, C, D, E, F, G);
tuple_columns!(A, B, C, D, E, F, G, H);
tuple_columns!(A, B, C, D, E, F, G, H, I);
tuple_columns!(A, B, C, D, E, F, G, H, I, J);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W);
tuple_columns!(A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X);

/// Describe the Diesel table `T` (single-column primary key) as the gqlize
/// model `name`.
pub fn model<T>(name: impl Into<String>) -> Definition
where
    T: Table + Default,
    T::FromClause: FromSql,
    T::AllColumns: DieselColumns,
    T::PrimaryKey: Column,
{
    let pk = <T::PrimaryKey as Column>::NAME;
    let columns = <T::AllColumns as DieselColumns>::columns();
    let mut define = IndexMap::new();
    for (column, data_type, nullable) in &columns {
        let is_pk = *column == pk;
        let integral = matches!(
            data_type.name.as_str(),
            "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT"
        );
        let field = camel_case(column);
        define.insert(
            field.clone(),
            FieldDefinition {
                data_type: data_type.clone(),
                field: (field != *column).then(|| column.to_string()),
                allow_null: Some(*nullable && !is_pk),
                default_value: None,
                primary_key: is_pk,
                auto_increment: is_pk && integral,
                unique: None,
                description: None,
                comment: None,
                writable: None,
                deprecated: None,
            },
        );
    }
    let has = |f: &str| define.contains_key(f);
    let timestamps = has("createdAt") && has("updatedAt");
    let paranoid = timestamps && has("deletedAt");
    let mut def: Definition = serde_json::from_value(serde_json::json!({
        "name": name.into(),
        "define": {},
    }))
    .expect("an empty definition");
    def.define = define;
    // a `table! { schema.table { ... } }` keeps its schema
    let full = table_name::<T>();
    let (schema, table) = match full.split_once('.') {
        Some((s, t)) => (Some(s.to_string()), t.to_string()),
        None => (None, full),
    };
    def.options.table_name = Some(table);
    def.options.schema = schema;
    def.options.freeze_table_name = true;
    def.options.timestamps = timestamps;
    def.options.paranoid = paranoid;
    def
}

/// The table's SQL name: Diesel renders it for us.
fn table_name<T>() -> String
where
    T: Table + Default,
    T::FromClause: FromSql,
{
    // the table's FROM clause, quoted for the backend, minus the quotes
    let sql = backend_sql(&T::default().from_clause());
    // `debug_query` appends ` -- binds: [...]`
    let sql = sql.split(" -- ").next().unwrap_or_default();
    sql.replace(['`', '"'], "")
}

/// A FROM clause Diesel can render for the first enabled backend.
#[cfg(feature = "sqlite")]
pub trait FromSql: ::diesel::query_builder::QueryFragment<::diesel::sqlite::Sqlite> {}
#[cfg(feature = "sqlite")]
impl<Q: ::diesel::query_builder::QueryFragment<::diesel::sqlite::Sqlite>> FromSql for Q {}
#[cfg(all(not(feature = "sqlite"), feature = "postgres"))]
pub trait FromSql: ::diesel::query_builder::QueryFragment<::diesel::pg::Pg> {}
#[cfg(all(not(feature = "sqlite"), feature = "postgres"))]
impl<Q: ::diesel::query_builder::QueryFragment<::diesel::pg::Pg>> FromSql for Q {}
#[cfg(all(not(feature = "sqlite"), not(feature = "postgres"), feature = "mysql"))]
pub trait FromSql: ::diesel::query_builder::QueryFragment<::diesel::mysql::Mysql> {}
#[cfg(all(not(feature = "sqlite"), not(feature = "postgres"), feature = "mysql"))]
impl<Q: ::diesel::query_builder::QueryFragment<::diesel::mysql::Mysql>> FromSql for Q {}

#[cfg(feature = "sqlite")]
fn backend_sql<Q: ::diesel::query_builder::QueryFragment<::diesel::sqlite::Sqlite>>(
    q: &Q,
) -> String {
    ::diesel::debug_query::<::diesel::sqlite::Sqlite, _>(q).to_string()
}

#[cfg(all(not(feature = "sqlite"), feature = "postgres"))]
fn backend_sql<Q: ::diesel::query_builder::QueryFragment<::diesel::pg::Pg>>(q: &Q) -> String {
    ::diesel::debug_query::<::diesel::pg::Pg, _>(q).to_string()
}

#[cfg(all(not(feature = "sqlite"), not(feature = "postgres"), feature = "mysql"))]
fn backend_sql<Q: ::diesel::query_builder::QueryFragment<::diesel::mysql::Mysql>>(q: &Q) -> String {
    ::diesel::debug_query::<::diesel::mysql::Mysql, _>(q).to_string()
}
