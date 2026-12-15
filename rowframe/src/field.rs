use std::str::{self, FromStr};

use crate::Error;

/// The encoding of a field in the result buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldFormat {
    /// The value is encoded as text.
    Text,
    /// The value is encoded as binary bytes.
    Binary,
}

/// Uniform or per-column field encodings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldFormats<'a> {
    /// One format for all fields, with the column count read from the wire.
    Uniform(FieldFormat),
    /// A format per column, in result order.
    PerColumn(&'a [FieldFormat]),
}

impl From<FieldFormat> for FieldFormats<'_> {
    fn from(format: FieldFormat) -> Self {
        Self::Uniform(format)
    }
}

impl FieldFormats<'_> {
    pub(crate) fn expected_count(self) -> Option<usize> {
        match self {
            Self::Uniform(_) => None,
            Self::PerColumn(formats) => Some(formats.len()),
        }
    }

    #[inline]
    pub(crate) fn format(self, column: usize) -> FieldFormat {
        match self {
            Self::Uniform(format) => format,
            Self::PerColumn(formats) => formats[column],
        }
    }
}

/// A nullable field borrowed from a response.
///
/// Use [`FromSql`] or `TryInto` to decode a value or borrow UTF-8 text or raw bytes.
/// A plain target returns [`Error::NullField`] for SQL NULL. An `Option<T>`
/// target returns `None` for NULL and decodes other values as `T`.
///
/// Conversions use the selected wire format and the target Rust type. Field
/// bytes can have the same shape across SQL types, so choose the target based
/// on the query.
///
/// - `bool` for PostgreSQL Boolean values
/// - `i8` and `u8` for PostgreSQL's internal `"char"` byte
/// - `i16`, `i32`, and `i64` for signed integers of 2, 4, or 8 binary bytes
///   with checked narrowing
/// - `u32` for 4-byte OID and transaction ID values and `u64` for 8-byte
///   extended transaction IDs
/// - `f32` for 4-byte floats and `f64` for 4-byte or 8-byte floats
/// - `u128` for binary or canonical text UUIDs
/// - `char` for one UTF-8 scalar, `&str` for UTF-8, and `&[u8]` or
///   `&[u8; N]` for the original wire bytes
/// - `String` for owned UTF-8 text and `Vec<u8>` for owned wire bytes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field<'a> {
    value: Option<&'a [u8]>,
    format: FieldFormat,
}

/// A Rust value that can be decoded from a SQL field.
///
/// Implement this trait on a local type to validate a domain value or
/// borrow part of a field. Delegate to an existing decoder to preserve
/// its NULL and wire-format checks.
///
/// ```
/// use rowframe::{Error, Field, FromSql};
///
/// struct AccountId(i64);
///
/// impl<'row> FromSql<'row> for AccountId {
///     fn from_sql(field: Field<'row>) -> Result<Self, Error> {
///         let id = i64::from_sql(field)?;
///         if id <= 0 {
///             return Err(Error::DecodeField { target: "positive AccountId" });
///         }
///         Ok(Self(id))
///     }
/// }
/// ```
pub trait FromSql<'row>: Sized {
    /// Decode a value and, where supported, borrow from the row's buffer.
    fn from_sql(field: Field<'row>) -> Result<Self, Error>;

    /// Decode with a PostgreSQL type name supplied by the caller, if available.
    ///
    /// The default uses the field's wire format and payload alone.
    fn from_sql_typed(field: Field<'row>, _postgres_type: &str) -> Result<Self, Error> {
        Self::from_sql(field)
    }
}

impl<'a> Field<'a> {
    pub(crate) const fn new(value: Option<&'a [u8]>, format: FieldFormat) -> Self {
        Self { value, format }
    }

    /// Borrow the wire payload, with `None` for SQL NULL.
    pub const fn as_bytes(self) -> Option<&'a [u8]> {
        self.value
    }

    /// Return the wire format used for this field.
    pub const fn format(self) -> FieldFormat {
        self.format
    }

    /// Return whether this field is SQL NULL.
    pub const fn is_null(self) -> bool {
        self.value.is_none()
    }

    #[inline]
    fn required(self) -> Result<&'a [u8], Error> {
        self.value.ok_or(Error::NullField)
    }

    fn optional<T>(
        self,
        decode: impl FnOnce(Self) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        if self.is_null() {
            Ok(None)
        } else {
            decode(self).map(Some)
        }
    }

    fn number<T: FromStr>(
        self,
        target: &'static str,
        binary: impl FnOnce(&[u8]) -> Option<T>,
    ) -> Result<T, Error> {
        let bytes = self.required()?;
        match self.format {
            FieldFormat::Text => parse(bytes),
            FieldFormat::Binary => binary(bytes),
        }
        .ok_or(Error::DecodeField { target })
    }

    fn postgres_char(self, target: &'static str) -> Result<u8, Error> {
        match (self.format, self.required()?) {
            (_, [value]) => Ok(*value),
            (FieldFormat::Text, []) => Ok(0),
            (FieldFormat::Text, [b'\\', a @ b'2'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7']) => {
                Ok((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'))
            }
            _ => Err(Error::DecodeField { target }),
        }
    }
}

impl<'a, T: FromSql<'a>> FromSql<'a> for Option<T> {
    fn from_sql(field: Field<'a>) -> Result<Self, Error> {
        field.optional(T::from_sql)
    }

    fn from_sql_typed(field: Field<'a>, postgres_type: &str) -> Result<Self, Error> {
        field.optional(|field| T::from_sql_typed(field, postgres_type))
    }
}

impl<'a, T> TryFrom<Field<'a>> for Option<T>
where
    T: TryFrom<Field<'a>, Error = Error>,
{
    type Error = Error;

    fn try_from(field: Field<'a>) -> Result<Self, Self::Error> {
        field.optional(T::try_from)
    }
}

impl<'a> FromSql<'a> for &'a [u8] {
    #[inline]
    fn from_sql(field: Field<'a>) -> Result<Self, Error> {
        field.required()
    }
}

impl<'a, const N: usize> FromSql<'a> for &'a [u8; N] {
    fn from_sql(field: Field<'a>) -> Result<Self, Error> {
        field
            .required()?
            .try_into()
            .map_err(|_| Error::DecodeField { target: "&[u8; N]" })
    }
}

impl<'a> FromSql<'a> for &'a str {
    #[inline]
    fn from_sql(field: Field<'a>) -> Result<Self, Error> {
        str::from_utf8(field.required()?).map_err(|_| Error::DecodeField { target: "&str" })
    }
}

impl FromSql<'_> for String {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        <&str>::from_sql(field).map(str::to_owned)
    }
}

impl FromSql<'_> for Vec<u8> {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        <&[u8]>::from_sql(field).map(<[u8]>::to_vec)
    }
}

impl FromSql<'_> for char {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        parse(field.required()?).ok_or(Error::DecodeField { target: "char" })
    }
}

impl FromSql<'_> for bool {
    #[inline]
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        match (field.format, field.required()?) {
            (FieldFormat::Text, b"t" | b"true") | (FieldFormat::Binary, [1]) => Ok(true),
            (FieldFormat::Text, b"f" | b"false") | (FieldFormat::Binary, [0]) => Ok(false),
            _ => Err(Error::DecodeField { target: "bool" }),
        }
    }
}

impl FromSql<'_> for u8 {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        field.postgres_char("u8")
    }
}

impl FromSql<'_> for i8 {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        Ok(i8::from_be_bytes([field.postgres_char("i8")?]))
    }
}

macro_rules! numeric {
    ($($kind:ty => $binary:expr),+ $(,)?) => {
        $(
            impl FromSql<'_> for $kind {
                #[inline]
                fn from_sql(field: Field<'_>) -> Result<Self, Error> {
                    field.number(stringify!($kind), $binary)
                }
            }
        )+
    };
}

numeric! {
    i16 => |bytes| signed(bytes)?.try_into().ok(),
    i32 => |bytes| signed(bytes)?.try_into().ok(),
    i64 => signed,
    u32 => |bytes| bytes.try_into().ok().map(u32::from_be_bytes),
    u64 => |bytes| bytes.try_into().ok().map(u64::from_be_bytes),
    f32 => real,
    f64 => |bytes| match bytes.len() {
        4 => real(bytes).map(f64::from),
        _ => bytes.try_into().ok().map(f64::from_be_bytes),
    },
}

impl FromSql<'_> for u128 {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let bytes = field.required()?;
        match field.format {
            FieldFormat::Text => uuid(bytes),
            FieldFormat::Binary => bytes.try_into().ok().map(u128::from_be_bytes),
        }
        .ok_or(Error::DecodeField { target: "u128" })
    }
}

impl<'a, const N: usize> TryFrom<Field<'a>> for &'a [u8; N] {
    type Error = Error;

    fn try_from(field: Field<'a>) -> Result<Self, Self::Error> {
        Self::from_sql(field)
    }
}

macro_rules! try_from_field {
    ($row:lifetime, $($kind:ty),+ $(,)?) => {
        $(
            impl<$row> TryFrom<Field<$row>> for $kind {
                type Error = Error;

                fn try_from(field: Field<$row>) -> Result<Self, Self::Error> {
                    Self::from_sql(field)
                }
            }
        )+
    };
}

try_from_field!('a, &'a [u8], &'a str, String, Vec<u8>, char, bool, u8, i8, i16, i32, i64, u32, u64, f32, f64, u128);

fn parse<T: FromStr>(bytes: &[u8]) -> Option<T> {
    str::from_utf8(bytes).ok()?.parse().ok()
}

fn signed(bytes: &[u8]) -> Option<i64> {
    match bytes.len() {
        2 => bytes.try_into().ok().map(i16::from_be_bytes).map(i64::from),
        4 => bytes.try_into().ok().map(i32::from_be_bytes).map(i64::from),
        _ => bytes.try_into().ok().map(i64::from_be_bytes),
    }
}

fn real(bytes: &[u8]) -> Option<f32> {
    bytes.try_into().ok().map(f32::from_be_bytes)
}

fn uuid(bytes: &[u8]) -> Option<u128> {
    if bytes.len() != 36 {
        return None;
    }
    let mut value = 0;
    for (position, &byte) in bytes.iter().enumerate() {
        if matches!(position, 8 | 13 | 18 | 23) {
            if byte != b'-' {
                return None;
            }
            continue;
        }
        let digit = match byte {
            b'0'..=b'9' => byte - b'0',
            b'a'..=b'f' => byte - b'a' + 10,
            b'A'..=b'F' => byte - b'A' + 10,
            _ => return None,
        };
        value = value * 16 + u128::from(digit);
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_decoder_passes_type_context_through_to_a_borrowing_codec() {
        #[derive(Debug, PartialEq)]
        struct Text<'a>(&'a str);

        impl<'a> FromSql<'a> for Text<'a> {
            fn from_sql(field: Field<'a>) -> Result<Self, Error> {
                <&str>::from_sql(field).map(Self)
            }

            fn from_sql_typed(field: Field<'a>, postgres_type: &str) -> Result<Self, Error> {
                if postgres_type == "pg_catalog.text" {
                    Self::from_sql(field)
                } else {
                    Err(Error::DecodeField { target: "Text" })
                }
            }
        }

        let bytes = *b"cat";
        let field = Field::new(Some(&bytes), FieldFormat::Binary);
        let value = Option::<Text<'_>>::from_sql_typed(field, "pg_catalog.text").unwrap();
        assert_eq!(value.unwrap().0.as_ptr(), bytes.as_ptr());
        assert!(Option::<Text<'_>>::from_sql_typed(field, "pg_catalog.uuid").is_err());
        let null = Field::new(None, FieldFormat::Binary);
        assert_eq!(Option::<Text<'_>>::from_sql_typed(null, "").unwrap(), None);
    }

    #[test]
    fn borrows_payloads_and_distinguishes_null_from_empty() {
        let bytes = *b"cat";
        let value = Field::new(Some(&bytes), FieldFormat::Binary);
        let text: &str = value.try_into().unwrap();
        let fixed: &[u8; 3] = value.try_into().unwrap();
        assert_eq!(text, "cat");
        assert_eq!(text.as_ptr(), bytes.as_ptr());
        assert!(std::ptr::eq(fixed, &bytes));

        let empty = Field::new(Some(b""), FieldFormat::Text);
        assert_eq!(Option::<&str>::try_from(empty).unwrap(), Some(""));
        let null = Field::new(None, FieldFormat::Text);
        assert_eq!(Option::<&str>::try_from(null).unwrap(), None);
        assert!(matches!(<&str>::try_from(null), Err(Error::NullField)));
    }

    #[test]
    fn decodes_owned_text_and_bytes() {
        let text = Field::new(Some(b"Ada"), FieldFormat::Text);
        assert_eq!(
            Option::<String>::try_from(text).unwrap().as_deref(),
            Some("Ada")
        );

        let bytes = Field::new(Some(&[0xff]), FieldFormat::Binary);
        assert_eq!(
            Option::<Vec<u8>>::try_from(bytes).unwrap().as_deref(),
            Some(&[0xff][..])
        );
        assert!(matches!(
            String::try_from(bytes),
            Err(Error::DecodeField { .. })
        ));

        let empty = Field::new(Some(b""), FieldFormat::Binary);
        assert_eq!(
            Option::<Vec<u8>>::try_from(empty).unwrap().as_deref(),
            Some(&[][..])
        );
        let null = Field::new(None, FieldFormat::Binary);
        assert_eq!(Option::<String>::try_from(null).unwrap(), None);
        assert_eq!(Option::<Vec<u8>>::try_from(null).unwrap(), None);
        assert!(matches!(String::try_from(null), Err(Error::NullField)));
        assert!(matches!(Vec::<u8>::try_from(null), Err(Error::NullField)));
    }

    #[test]
    fn checks_width_range_and_wire_format() {
        let binary = FieldFormat::Binary;
        let text = FieldFormat::Text;
        let small = (-321_i16).to_be_bytes();
        let wide = 65_536_i64.to_be_bytes();
        let real = 1.5_f32.to_be_bytes();

        assert_eq!(
            i64::try_from(Field::new(Some(&small), binary)).unwrap(),
            -321
        );
        assert!(matches!(
            i16::try_from(Field::new(Some(&wide), binary)),
            Err(Error::DecodeField { target: "i16" }),
        ));
        assert_eq!(f64::try_from(Field::new(Some(&real), binary)).unwrap(), 1.5);
        assert_eq!(i32::try_from(Field::new(Some(b"19"), text)).unwrap(), 19);
        assert!(bool::try_from(Field::new(Some(b"t"), text)).unwrap());
        assert!(!bool::try_from(Field::new(Some(&[0]), binary)).unwrap());
        assert!(bool::try_from(Field::new(Some(b"t"), binary)).is_err());
    }

    #[test]
    fn decodes_uuid_and_character_representations() {
        let binary = FieldFormat::Binary;
        let text = FieldFormat::Text;
        let uuid = 0x1234_5678_90ab_4cde_8f01_2345_6789_abcd_u128;
        assert_eq!(
            u128::try_from(Field::new(Some(&uuid.to_be_bytes()), binary)).unwrap(),
            uuid,
        );
        assert_eq!(
            u128::try_from(Field::new(
                Some(b"12345678-90AB-4cde-8f01-23456789abcd"),
                text
            ))
            .unwrap(),
            uuid,
        );
        assert!(
            u128::try_from(Field::new(
                Some(b"12345678_90ab-4cde-8f01-23456789abcd"),
                text
            ))
            .is_err()
        );
        assert_eq!(
            char::try_from(Field::new(Some("é".as_bytes()), text)).unwrap(),
            'é'
        );
        assert!(char::try_from(Field::new(Some("e\u{301}".as_bytes()), text)).is_err());
        assert_eq!(u8::try_from(Field::new(Some(br"\377"), text)).unwrap(), 255);
        assert_eq!(i8::try_from(Field::new(Some(&[255]), binary)).unwrap(), -1);
        assert_eq!(u8::try_from(Field::new(Some(b""), text)).unwrap(), 0);
    }
}
