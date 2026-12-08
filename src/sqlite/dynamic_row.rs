use std::sync::Arc;

use crate::Error;

use super::{SqliteError, ToSql, Value};

/// An owned value in one of SQLite's five storage classes.
#[derive(Clone, Debug, PartialEq)]
pub enum SqliteValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl From<Value<'_>> for SqliteValue {
    fn from(value: Value<'_>) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Integer(value) => Self::Integer(value),
            Value::Real(value) => Self::Real(value),
            Value::Text(value) => Self::Text(value.to_owned()),
            Value::Blob(value) => Self::Blob(value.to_vec()),
        }
    }
}

impl ToSql for SqliteValue {
    fn to_sql(&self) -> Value<'_> {
        match self {
            Self::Null => Value::Null,
            Self::Integer(value) => Value::Integer(*value),
            Self::Real(value) => Value::Real(*value),
            Self::Text(value) => Value::Text(value),
            Self::Blob(value) => Value::Blob(value),
        }
    }
}

/// A result row that owns its values and shares column names with other rows.
#[derive(Debug)]
pub struct SqliteRow {
    columns: Arc<[String]>,
    values: Vec<SqliteValue>,
}

/// The row type returned by SQLite's dynamic query builders.
pub type Row = SqliteRow;

impl SqliteRow {
    pub(super) fn new(columns: Arc<[String]>, values: Vec<SqliteValue>) -> Self {
        debug_assert_eq!(columns.len(), values.len());
        Self { columns, values }
    }

    /// Column names in result order.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Decode an indexed or named value, borrowing from the row when supported.
    pub fn try_get<'row, T: FromSqlite<'row>, I: ColumnIndex>(
        &'row self,
        index: I,
    ) -> Result<T, Error> {
        T::from_sqlite(self.try_get_raw(index)?)
    }

    /// Decode a value, panicking if the column is missing or cannot be decoded.
    #[track_caller]
    pub fn get<'row, T: FromSqlite<'row>, I: ColumnIndex>(&'row self, index: I) -> T {
        self.try_get(index).expect("cannot read SQLite column")
    }

    /// Borrow the SQLite storage value of a column.
    pub fn try_get_raw(&self, index: impl ColumnIndex) -> Result<Value<'_>, Error> {
        let index = index.index(self)?;
        self.values.get(index).map(ToSql::to_sql).ok_or_else(|| {
            SqliteError::ColumnIndexOutOfBounds {
                index,
                len: self.values.len(),
            }
            .into()
        })
    }
}

/// A column name or zero-based index.
pub trait ColumnIndex {
    fn index(self, row: &SqliteRow) -> Result<usize, Error>;
}

impl ColumnIndex for usize {
    fn index(self, _: &SqliteRow) -> Result<usize, Error> {
        Ok(self)
    }
}

impl ColumnIndex for &str {
    fn index(self, row: &SqliteRow) -> Result<usize, Error> {
        row.columns
            .iter()
            .rposition(|name| name == self)
            .ok_or_else(|| SqliteError::ColumnNotFound { name: self.into() }.into())
    }
}

impl ColumnIndex for String {
    fn index(self, row: &SqliteRow) -> Result<usize, Error> {
        self.as_str().index(row)
    }
}

impl ColumnIndex for &String {
    fn index(self, row: &SqliteRow) -> Result<usize, Error> {
        self.as_str().index(row)
    }
}

/// Decode a value according to its SQLite storage class.
pub trait FromSqlite<'row>: Sized {
    fn from_sqlite(value: Value<'row>) -> Result<Self, Error>;
}

/// Decode a projection from the named or positional fields of a row.
pub trait FromNamedRow<'row, R = SqliteRow>: Sized {
    fn from_row(row: &'row R) -> Result<Self, Error>;
}

macro_rules! tuple_rows {
    ($(($index:tt, $ty:ident)),+ $(,)?) => {
        impl<'row, $($ty: FromSqlite<'row>),+> FromNamedRow<'row> for ($($ty,)+) {
            fn from_row(row: &'row SqliteRow) -> Result<Self, Error> {
                Ok(($(row.try_get($index)?,)+))
            }
        }
    };
}

macro_rules! tuple_arities {
    ([$($done:tt),*] $next:tt $(, $rest:tt)*) => {
        tuple_rows!($($done,)* $next);
        tuple_arities!([$($done,)* $next] $($rest),*);
    };
    ([$($done:tt),*]) => {};
}

tuple_arities! {
    [] (0, A), (1, B), (2, C), (3, D), (4, E), (5, F), (6, G), (7, H),
    (8, I), (9, J), (10, K), (11, L), (12, M), (13, N), (14, O), (15, P)
}

impl<'row> FromSqlite<'row> for Value<'row> {
    fn from_sqlite(value: Value<'row>) -> Result<Self, Error> {
        Ok(value)
    }
}

impl<'row, T: FromSqlite<'row>> FromSqlite<'row> for Option<T> {
    fn from_sqlite(value: Value<'row>) -> Result<Self, Error> {
        match value {
            Value::Null => Ok(None),
            value => T::from_sqlite(value).map(Some),
        }
    }
}

fn wrong_type(value: Value<'_>, target: &'static str) -> Error {
    match value {
        Value::Null => Error::NullField,
        _ => Error::DecodeField { target },
    }
}

macro_rules! integer_decode {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl FromSqlite<'_> for $ty {
                fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
                    let Value::Integer(integer) = value else {
                        return Err(wrong_type(value, stringify!($ty)));
                    };
                    integer.try_into().map_err(|_| Error::DecodeField {
                        target: stringify!($ty),
                    })
                }
            }
        )+
    };
}

integer_decode!(i8, i16, i32, isize, u8, u16, u32, u64, usize);

impl FromSqlite<'_> for i64 {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        match value {
            Value::Integer(integer) => Ok(integer),
            _ => Err(wrong_type(value, "i64")),
        }
    }
}

impl FromSqlite<'_> for bool {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        match value {
            Value::Integer(integer) => Ok(integer != 0),
            _ => Err(wrong_type(value, "bool")),
        }
    }
}

impl FromSqlite<'_> for f64 {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        match value {
            Value::Real(real) => Ok(real),
            Value::Integer(integer) => Ok(integer as f64),
            _ => Err(wrong_type(value, "f64")),
        }
    }
}

impl FromSqlite<'_> for f32 {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        f64::from_sqlite(value)
            .map(|real| real as f32)
            .map_err(|_| wrong_type(value, "f32"))
    }
}

impl<'row> FromSqlite<'row> for &'row str {
    fn from_sqlite(value: Value<'row>) -> Result<Self, Error> {
        match value {
            Value::Text(text) => Ok(text),
            _ => Err(wrong_type(value, "&str")),
        }
    }
}

impl FromSqlite<'_> for String {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        <&str>::from_sqlite(value)
            .map(str::to_owned)
            .map_err(|_| wrong_type(value, "String"))
    }
}

impl<'row> FromSqlite<'row> for &'row [u8] {
    fn from_sqlite(value: Value<'row>) -> Result<Self, Error> {
        match value {
            Value::Blob(blob) => Ok(blob),
            _ => Err(wrong_type(value, "&[u8]")),
        }
    }
}

impl FromSqlite<'_> for Vec<u8> {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        <&[u8]>::from_sqlite(value)
            .map(<[u8]>::to_vec)
            .map_err(|_| wrong_type(value, "Vec<u8>"))
    }
}

impl<'row, const N: usize> FromSqlite<'row> for &'row [u8; N] {
    fn from_sqlite(value: Value<'row>) -> Result<Self, Error> {
        <&[u8]>::from_sqlite(value)
            .and_then(|bytes| bytes.try_into().map_err(|_| wrong_type(value, "&[u8; N]")))
    }
}

impl<const N: usize> FromSqlite<'_> for [u8; N] {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        <&[u8; N]>::from_sqlite(value).copied()
    }
}

#[cfg(feature = "uuid")]
impl FromSqlite<'_> for uuid::Uuid {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        match value {
            Value::Blob(blob) => Self::from_slice(blob),
            Value::Text(text) => Self::parse_str(text),
            _ => return Err(wrong_type(value, "Uuid")),
        }
        .map_err(|_| wrong_type(value, "Uuid"))
    }
}

#[cfg(feature = "json")]
impl FromSqlite<'_> for serde_json::Value {
    fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
        let Value::Text(text) = value else {
            return Err(wrong_type(value, "JsonValue"));
        };
        serde_json::from_str(text).map_err(|_| wrong_type(value, "JsonValue"))
    }
}

#[cfg(all(feature = "json", feature = "serde"))]
/// A typed JSON value, stored in SQLite as TEXT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Json<T>(pub T);

#[cfg(all(feature = "json", feature = "serde"))]
impl<T: serde::Serialize> serde::Serialize for Json<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

#[cfg(all(feature = "json", feature = "serde"))]
impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Json<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self)
    }
}

#[cfg(all(feature = "json", feature = "serde"))]
impl<'row, T: serde::Deserialize<'row>> FromSqlite<'row> for Json<T> {
    fn from_sqlite(value: Value<'row>) -> Result<Self, Error> {
        let Value::Text(text) = value else {
            return Err(wrong_type(value, "Json"));
        };
        serde_json::from_str(text)
            .map(Self)
            .map_err(|_| wrong_type(value, "Json"))
    }
}

#[cfg(feature = "chrono")]
mod datetime {
    use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Utc};

    use super::{Error, FromSqlite, Value, wrong_type};

    impl FromSqlite<'_> for DateTime<Utc> {
        fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
            timestamp(value)
                .map(|time| time.to_utc())
                .ok_or_else(|| wrong_type(value, "DateTime<Utc>"))
        }
    }

    impl FromSqlite<'_> for DateTime<FixedOffset> {
        fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
            timestamp(value).ok_or_else(|| wrong_type(value, "DateTime<FixedOffset>"))
        }
    }

    impl FromSqlite<'_> for NaiveDateTime {
        fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
            timestamp(value)
                .and_then(|time| time.naive_utc().checked_add_offset(*time.offset()))
                .ok_or_else(|| wrong_type(value, "NaiveDateTime"))
        }
    }

    impl FromSqlite<'_> for NaiveDate {
        fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
            let Value::Text(text) = value else {
                return Err(wrong_type(value, "NaiveDate"));
            };
            text.parse().map_err(|_| wrong_type(value, "NaiveDate"))
        }
    }

    impl FromSqlite<'_> for NaiveTime {
        fn from_sqlite(value: Value<'_>) -> Result<Self, Error> {
            let Value::Text(text) = value else {
                return Err(wrong_type(value, "NaiveTime"));
            };
            ["%T%.f", "%R", "%RZ", "%T%.fZ", "%R%:z", "%T%.f%:z"]
                .into_iter()
                .find_map(|format| NaiveTime::parse_from_str(text, format).ok())
                .ok_or_else(|| wrong_type(value, "NaiveTime"))
        }
    }

    fn timestamp(value: Value<'_>) -> Option<DateTime<FixedOffset>> {
        match value {
            Value::Integer(seconds) => DateTime::from_timestamp(seconds, 0).map(as_fixed),
            Value::Real(days) => {
                let timestamp = (days - 2_440_587.5) * 86_400.0;
                if !timestamp.is_finite() {
                    return None;
                }
                let seconds = timestamp.floor();
                let nanos = ((timestamp - seconds) * 1e9) as u32;
                DateTime::from_timestamp(seconds as i64, nanos).map(as_fixed)
            }
            Value::Text(text) => parse_timestamp(text),
            _ => None,
        }
    }

    fn as_fixed(time: DateTime<Utc>) -> DateTime<FixedOffset> {
        time.fixed_offset()
    }

    fn parse_timestamp(text: &str) -> Option<DateTime<FixedOffset>> {
        DateTime::parse_from_rfc3339(text).ok().or_else(|| {
            let (with_offset, without_offset) = if text.contains('T') {
                (["%FT%T%.f%:z", "%FT%R%:z"], ["%FT%T%.f", "%FT%R"])
            } else {
                (["%F %T%.f%:z", "%F %R%:z"], ["%F %T%.f", "%F %R"])
            };
            with_offset
                .into_iter()
                .find_map(|format| DateTime::parse_from_str(text, format).ok())
                .or_else(|| {
                    let text = text.strip_suffix('Z').unwrap_or(text);
                    without_offset.into_iter().find_map(|format| {
                        NaiveDateTime::parse_from_str(text, format)
                            .ok()
                            .map(|time| time.and_utc().fixed_offset())
                    })
                })
        })
    }
}
