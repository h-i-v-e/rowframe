/// A native SQLite parameter value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(&'a str),
    Blob(&'a [u8]),
}

/// A declared SQLite parameter storage class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueType {
    /// Accept any storage class when binding this parameter.
    Any,
    Null,
    Integer,
    Real,
    Text,
    Blob,
}

impl Value<'_> {
    pub(super) fn value_type(self) -> ValueType {
        match self {
            Self::Null => ValueType::Null,
            Self::Integer(_) => ValueType::Integer,
            Self::Real(_) => ValueType::Real,
            Self::Text(_) => ValueType::Text,
            Self::Blob(_) => ValueType::Blob,
        }
    }
}

/// A Rust value that can be bound using a SQLite storage class.
pub trait ToSql {
    /// Return the native SQLite value, borrowing text or bytes when possible.
    fn to_sql(&self) -> Value<'_>;
}

impl ToSql for Value<'_> {
    fn to_sql(&self) -> Value<'_> {
        *self
    }
}

macro_rules! scalar_values {
    ($($ty:ty => $variant:ident);+ $(;)?) => {
        $(
            impl ToSql for $ty {
                fn to_sql(&self) -> Value<'_> {
                    Value::$variant((*self).into())
                }
            }
        )+
    };
}

scalar_values! {
    bool => Integer;
    i16 => Integer;
    i32 => Integer;
    i64 => Integer;
    f32 => Real;
    f64 => Real;
}

impl<T: ToSql> ToSql for &T {
    fn to_sql(&self) -> Value<'_> {
        T::to_sql(self)
    }
}

impl ToSql for &str {
    fn to_sql(&self) -> Value<'_> {
        Value::Text(self)
    }
}

impl ToSql for String {
    fn to_sql(&self) -> Value<'_> {
        Value::Text(self)
    }
}

impl ToSql for &[u8] {
    fn to_sql(&self) -> Value<'_> {
        Value::Blob(self)
    }
}

impl<const N: usize> ToSql for [u8; N] {
    fn to_sql(&self) -> Value<'_> {
        Value::Blob(self)
    }
}

impl ToSql for Vec<u8> {
    fn to_sql(&self) -> Value<'_> {
        Value::Blob(self)
    }
}

#[cfg(feature = "uuid")]
impl ToSql for uuid::Uuid {
    fn to_sql(&self) -> Value<'_> {
        Value::Blob(self.as_bytes())
    }
}

impl<T: ToSql> ToSql for Option<T> {
    fn to_sql(&self) -> Value<'_> {
        self.as_ref().map_or(Value::Null, ToSql::to_sql)
    }
}
