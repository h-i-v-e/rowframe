use std::fmt;

use super::{PostgresError, PostgresFormat, types};
use crate::Error;

/// A PostgreSQL parameter type, identified by its wire protocol OID.
#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(transparent)]
pub struct ParamType(u32);

#[allow(non_upper_case_globals)]
impl ParamType {
    /// Let the database infer the parameter type.
    pub const Infer: Self = Self(0);
    /// Boolean.
    pub const Boolean: Self = Self(16);
    /// A sequence of bytes.
    pub const Blob: Self = Self(17);
    /// A 64-bit signed integer.
    pub const BigInt: Self = Self(20);
    /// A 16-bit signed integer.
    pub const SmallInt: Self = Self(21);
    /// A 32-bit signed integer.
    pub const Integer: Self = Self(23);
    /// UTF-8 text.
    pub const Text: Self = Self(25);
    /// A 32-bit floating-point number.
    pub const Real: Self = Self(700);
    /// A 64-bit floating-point number.
    pub const DoublePrecision: Self = Self(701);

    pub(crate) const fn from_code(code: u32) -> Self {
        Self(code)
    }

    pub(crate) const fn code(self) -> u32 {
        self.0
    }
}

impl fmt::Debug for ParamType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match *self {
            Self::Infer => "Infer",
            Self::Boolean => "Boolean",
            Self::Blob => "Blob",
            Self::BigInt => "BigInt",
            Self::SmallInt => "SmallInt",
            Self::Integer => "Integer",
            Self::Text => "Text",
            Self::Real => "Real",
            Self::DoublePrecision => "DoublePrecision",
            Self(code) => {
                if let Some(name) = super::types::name(code) {
                    return f.write_str(name);
                }
                return f.debug_tuple("ParamType").field(&code).finish();
            }
        };
        f.write_str(name)
    }
}

/// Scratch space for bytes produced by a PostgreSQL parameter encoder.
pub struct ParameterBuffer<'a> {
    bytes: &'a mut Vec<u8>,
    parameter: Option<usize>,
    #[cfg(feature = "postgres-array")]
    array_types: Option<&'a (ParamType, ParamType)>,
    #[cfg(feature = "postgres-array")]
    element_start: Option<usize>,
}

impl<'a> ParameterBuffer<'a> {
    pub(crate) fn new(buffer: &'a mut Vec<u8>) -> Self {
        Self {
            bytes: buffer,
            parameter: None,
            #[cfg(feature = "postgres-array")]
            array_types: None,
            #[cfg(feature = "postgres-array")]
            element_start: None,
        }
    }

    /// Append wire bytes to the current parameter.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        #[cfg(feature = "postgres-array")]
        if self.element_start == Some(self.position()) {
            // A generated element needs room to backfill its length after encoding.
            return self.write_prefixed([0; 4], bytes);
        }
        self.bytes.try_reserve(bytes.len())?;
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    /// Encode an array using its array and element types resolved on the server.
    ///
    /// For a user-defined array, both OIDs must describe the same array on the
    /// connection that will receive the parameter. This method verifies built-in
    /// pairs and passes the resolved element type to [`super::PgArray`].
    #[cfg(feature = "postgres-array")]
    pub fn encode_array<'value>(
        &mut self,
        value: &'value (impl ToSql + ?Sized),
        array_type: ParamType,
        element_type: ParamType,
    ) -> Result<EncodedParameter<'value>, Error> {
        match types::array_element(array_type) {
            Some(expected) if expected == element_type => {}
            None if array_type != ParamType::Infer
                && element_type != ParamType::Infer
                && array_type != element_type
                && types::name(types::oid(array_type)).is_none()
                && types::name(types::oid(element_type)).is_none() => {}
            _ => {
                return Err(Error::InvalidInput(
                    "invalid PostgreSQL array and element type pair",
                ));
            }
        }

        let start = self.position();
        let mut out = ParameterBuffer {
            bytes: self.bytes,
            parameter: self.parameter,
            array_types: Some(&(array_type, element_type)),
            element_start: self.element_start,
        };
        let encoded = value
            .encode_for(array_type, &mut out)
            .and_then(|encoded| encoded.for_type(array_type, out.parameter));
        if encoded.is_err() {
            self.truncate(start);
        }
        encoded
    }

    #[cfg(feature = "postgres-array")]
    pub(super) fn array_types(&self) -> Option<(ParamType, ParamType)> {
        self.array_types.copied()
    }

    pub(crate) fn position(&self) -> usize {
        self.bytes.len()
    }

    pub(crate) fn truncate(&mut self, position: usize) {
        self.bytes.truncate(position);
    }

    #[cfg(feature = "postgres-array")]
    pub(crate) fn overwrite(&mut self, position: usize, bytes: &[u8]) {
        self.bytes[position..position + bytes.len()].copy_from_slice(bytes);
    }

    #[cfg(feature = "postgres-array")]
    fn write_prefixed(&mut self, prefix: [u8; 4], bytes: &[u8]) -> Result<(), Error> {
        self.bytes.try_reserve(prefix.len() + bytes.len())?;
        self.bytes.extend_from_slice(&prefix);
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    #[cfg(feature = "postgres-array")]
    #[inline]
    pub(crate) fn write_element<P: ToSql + ?Sized>(
        &mut self,
        value: &P,
        ty: ParamType,
    ) -> Result<bool, Error> {
        let start = self.position();
        let result = (|| {
            let mut out = ParameterBuffer {
                element_start: Some(start),
                ..ParameterBuffer::new(self.bytes)
            };
            let encoded = value.encode_for(ty, &mut out)?.for_type(ty, None)?;
            let bytes: &[u8] = match &encoded.value {
                Payload::Null => {
                    self.truncate(start);
                    self.write_prefixed((-1_i32).to_be_bytes(), &[])?;
                    return Ok(true);
                }
                _ if encoded.format != PostgresFormat::Binary => {
                    return Err(Error::InvalidInput(
                        "PostgreSQL array elements must use binary encoding",
                    ));
                }
                Payload::Written(..) if self.position() > start => {
                    let len = self.position() - start - size_of::<i32>();
                    self.overwrite(start, &element_length(len)?);
                    return Ok(false);
                }
                Payload::Written(..) => &[],
                Payload::Borrowed(bytes) => bytes,
                Payload::Inline(bytes, len) => &bytes[..*len],
            };
            self.truncate(start);
            self.write_prefixed(element_length(bytes.len())?, bytes)?;
            Ok(false)
        })();
        if result.is_err() {
            self.truncate(start);
        }
        result
    }
}

#[cfg(feature = "postgres-array")]
fn element_length(len: usize) -> Result<[u8; 4], Error> {
    i32::try_from(len)
        .map(i32::to_be_bytes)
        .map_err(|_| Error::InvalidInput("PostgreSQL array element is too large"))
}

/// The type, format, and payload of an encoded PostgreSQL parameter.
#[derive(Clone, Copy)]
pub struct EncodedParameter<'a> {
    pub(super) ty: ParamType,
    pub(super) format: PostgresFormat,
    value: Payload<'a>,
}

#[derive(Clone, Copy)]
enum Payload<'a> {
    Null,
    Borrowed(&'a [u8]),
    Inline([u8; 8], usize),
    Written(usize, usize),
}

impl<'a> EncodedParameter<'a> {
    /// Bind a borrowed binary payload. `None` binds SQL NULL.
    pub const fn binary(ty: ParamType, value: Option<&'a [u8]>) -> Self {
        Self::borrowed(ty, PostgresFormat::Binary, value)
    }

    /// Bind a borrowed text payload. `None` binds SQL NULL.
    pub fn text(ty: ParamType, value: Option<&'a str>) -> Self {
        Self::borrowed(ty, PostgresFormat::Text, value.map(str::as_bytes))
    }

    /// Bind the bytes appended to the current parameter buffer.
    pub const fn written(ty: ParamType, format: PostgresFormat) -> Self {
        Self {
            ty,
            format,
            value: Payload::Written(0, 0),
        }
    }

    /// Bind SQL NULL with the specified type.
    pub const fn null(ty: ParamType) -> Self {
        Self::borrowed(ty, PostgresFormat::Text, None)
    }

    const fn borrowed(ty: ParamType, format: PostgresFormat, value: Option<&'a [u8]>) -> Self {
        let value = match value {
            Some(bytes) => Payload::Borrowed(bytes),
            None => Payload::Null,
        };
        Self { ty, format, value }
    }

    pub(super) fn inline<const N: usize>(ty: ParamType, bytes: [u8; N]) -> Self {
        let mut storage = [0; 8];
        storage[..N].copy_from_slice(&bytes);
        Self {
            ty,
            format: PostgresFormat::Binary,
            value: Payload::Inline(storage, N),
        }
    }

    fn for_type(mut self, ty: ParamType, parameter: Option<usize>) -> Result<Self, Error> {
        if ty != ParamType::Infer {
            if self.ty != ParamType::Infer && self.ty != ty {
                return Err(encoding_type_mismatch(parameter, ty, self.ty));
            }
            self.ty = ty;
        }
        Ok(self)
    }

    fn finish(&mut self, start: usize, buffer: &mut Vec<u8>) {
        if matches!(self.value, Payload::Written(..)) {
            self.value = Payload::Written(start, buffer.len() - start);
        } else {
            buffer.truncate(start);
        }
    }

    pub(super) fn payload_len(&self) -> usize {
        match self.value {
            Payload::Null => 0,
            Payload::Borrowed(bytes) => bytes.len(),
            Payload::Inline(_, len) | Payload::Written(_, len) => len,
        }
    }

    pub(super) fn bytes<'b>(&'b self, buffer: &'b [u8]) -> Option<&'b [u8]> {
        match &self.value {
            Payload::Null => None,
            Payload::Borrowed(bytes) => Some(bytes),
            Payload::Inline(bytes, len) => Some(&bytes[..*len]),
            Payload::Written(start, len) => Some(&buffer[*start..*start + *len]),
        }
    }
}

/// A Rust value that can supply a PostgreSQL wire parameter.
///
/// Forward to a built-in encoder when a domain type shares its PostgreSQL
/// representation. The returned [`EncodedParameter`] can borrow from `self`.
/// Use [`ParameterBuffer`] for transformed bytes that need scratch space.
///
/// ```
/// use rowframe::{Error, postgres::{EncodedParameter, ParameterBuffer, ToSql}};
///
/// struct AccountId(i64);
///
/// impl ToSql for AccountId {
///     fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
///         self.0.encode(out)
///     }
/// }
/// ```
pub trait ToSql {
    /// Supply the OID and either borrow the payload or append bytes to `out`.
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error>;

    /// Encode for the parameter type declared by the caller.
    ///
    /// With [`ParamType::Infer`], the encoder chooses the type. Otherwise, the
    /// default requires the encoded type to match or be inferred, and binds
    /// the payload with the declared type. Override to support other wire encodings.
    fn encode_for<'a>(
        &'a self,
        ty: ParamType,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'a>, Error> {
        let start = out.position();
        // An encoder may delegate to another encoder using its own type context.
        // Apply the prepared statement's positional check to the outer value.
        let parameter = out.parameter.take();
        let encoded = self
            .encode(out)
            .and_then(|encoded| encoded.for_type(ty, parameter));
        out.parameter = parameter;
        if encoded.is_err() {
            out.truncate(start);
        }
        encoded
    }

    /// The type to use for `Option<Self>::None`, if known from the Rust type.
    fn sql_type() -> ParamType
    where
        Self: Sized,
    {
        ParamType::Infer
    }

    /// The wire format to use when binding a typed SQL NULL.
    ///
    /// Types without a binary receive function must override this to return
    /// [`PostgresFormat::Text`], even when there are no bytes to decode.
    fn null_format() -> PostgresFormat
    where
        Self: Sized,
    {
        PostgresFormat::Binary
    }
}

/// A PostgreSQL parameter whose payload is already encoded.
#[derive(Clone, Copy, Debug)]
pub enum Param<'a> {
    /// SQL NULL using the supplied type.
    Null(ParamType),
    /// Bytes in the type's binary encoding.
    Binary(ParamType, &'a [u8]),
    /// The type's text representation.
    Text(ParamType, &'a str),
}

impl ToSql for Param<'_> {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(match *self {
            Self::Null(ty) => EncodedParameter::null(ty),
            Self::Binary(ty, bytes) => EncodedParameter::binary(ty, Some(bytes)),
            Self::Text(ty, text) => EncodedParameter::text(ty, Some(text)),
        })
    }
}

macro_rules! scalar_parameters {
    ($($rust:ty => $ty:ident, $value:expr);+ $(;)?) => {
        $(
            impl ToSql for $rust {
                fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
                    Ok(EncodedParameter::inline(Self::sql_type(), ($value)(*self)))
                }
                fn sql_type() -> ParamType {
                    ParamType::$ty
                }
            }
        )+
    };
}

scalar_parameters! {
    bool => Boolean, |value| [u8::from(value)];
    i16 => SmallInt, i16::to_be_bytes;
    i32 => Integer, i32::to_be_bytes;
    i64 => BigInt, i64::to_be_bytes;
    f32 => Real, f32::to_be_bytes;
    f64 => DoublePrecision, f64::to_be_bytes;
}

impl ToSql for u128 {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        out.write(&self.to_be_bytes())?;
        Ok(EncodedParameter::written(
            Self::sql_type(),
            PostgresFormat::Binary,
        ))
    }

    fn sql_type() -> ParamType {
        types::Uuid
    }
}

impl<T: ToSql> ToSql for &T {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        T::encode(self, out)
    }

    fn encode_for<'a>(
        &'a self,
        ty: ParamType,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'a>, Error> {
        T::encode_for(self, ty, out)
    }

    fn sql_type() -> ParamType {
        T::sql_type()
    }

    fn null_format() -> PostgresFormat {
        T::null_format()
    }
}

impl ToSql for &str {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        encode_text(self, ParamType::Text, None)
    }

    fn encode_for<'a>(
        &'a self,
        ty: ParamType,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'a>, Error> {
        encode_text(self, ty, out.parameter)
    }

    fn sql_type() -> ParamType {
        ParamType::Text
    }
}

impl ToSql for String {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        encode_text(self, ParamType::Text, None)
    }

    fn encode_for<'a>(
        &'a self,
        ty: ParamType,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'a>, Error> {
        encode_text(self, ty, out.parameter)
    }

    fn sql_type() -> ParamType {
        ParamType::Text
    }
}

impl ToSql for &[u8] {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::binary(ParamType::Blob, Some(self)))
    }

    fn sql_type() -> ParamType {
        ParamType::Blob
    }
}

impl<const N: usize> ToSql for [u8; N] {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::binary(ParamType::Blob, Some(self)))
    }

    fn sql_type() -> ParamType {
        ParamType::Blob
    }
}

impl ToSql for Vec<u8> {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::binary(ParamType::Blob, Some(self)))
    }

    fn sql_type() -> ParamType {
        ParamType::Blob
    }
}

impl<T: ToSql> ToSql for Option<T> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        match self {
            Some(value) => value.encode(out),
            None => Ok(EncodedParameter::borrowed(
                T::sql_type(),
                T::null_format(),
                None,
            )),
        }
    }

    fn encode_for<'a>(
        &'a self,
        ty: ParamType,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'a>, Error> {
        match self {
            Some(value) => value.encode_for(ty, out),
            None if ty == ParamType::Infer || out.parameter.is_some() => {
                EncodedParameter::borrowed(T::sql_type(), T::null_format(), None)
                    .for_type(ty, out.parameter)
            }
            None => Ok(EncodedParameter::borrowed(ty, T::null_format(), None)),
        }
    }

    fn sql_type() -> ParamType {
        T::sql_type()
    }

    fn null_format() -> PostgresFormat {
        T::null_format()
    }
}

fn encode_text(
    value: &str,
    ty: ParamType,
    parameter: Option<usize>,
) -> Result<EncodedParameter<'_>, Error> {
    let ty = match ty {
        ParamType::Infer => ParamType::Text,
        ParamType::Text | types::VarChar | types::BpChar | types::Name => ty,
        _ => return Err(encoding_type_mismatch(parameter, ty, ParamType::Text)),
    };
    let bytes = value.as_bytes();
    validate_text(bytes)?;
    Ok(EncodedParameter::binary(ty, Some(bytes)))
}

fn encoding_type_mismatch(
    parameter: Option<usize>,
    expected: ParamType,
    actual: ParamType,
) -> Error {
    match parameter {
        Some(parameter) => PostgresError::ParameterType {
            parameter,
            expected,
            actual,
        }
        .into(),
        None => Error::InvalidInput(
            "encoded parameter type does not match the requested PostgreSQL type",
        ),
    }
}

fn validate_text(bytes: &[u8]) -> Result<(), Error> {
    if bytes.contains(&0) {
        return Err(Error::InvalidInput("text parameter contains NUL"));
    }
    Ok(())
}

const INLINE_PARAMETERS: usize = 16;

pub(super) struct Parameters<'a> {
    inline: [EncodedParameter<'a>; INLINE_PARAMETERS],
    len: usize,
    overflow: Vec<EncodedParameter<'a>>,
}

impl<'a> Parameters<'a> {
    pub(super) fn new<P: ToSql + ?Sized>(
        params: &[&'a P],
        expected: Option<&[ParamType]>,
        buffer: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        if let Some(expected) = expected
            && expected.len() != params.len()
        {
            return Err(Error::ParameterCount {
                expected: expected.len(),
                actual: params.len(),
            });
        }

        buffer.clear();
        let mut parameters = Self {
            inline: [EncodedParameter::null(ParamType::Infer); INLINE_PARAMETERS],
            len: params.len(),
            overflow: Vec::new(),
        };
        let slots = if let Some(inline) = parameters.inline.get_mut(..params.len()) {
            inline
        } else {
            parameters.overflow.try_reserve_exact(params.len())?;
            parameters
                .overflow
                .resize(params.len(), EncodedParameter::null(ParamType::Infer));
            &mut parameters.overflow
        };
        for (index, (slot, &param)) in slots.iter_mut().zip(params).enumerate() {
            let start = buffer.len();
            let ty = expected.map_or(ParamType::Infer, |types| types[index]);
            let result = (|| -> Result<_, Error> {
                let mut out = ParameterBuffer::new(buffer);
                let mut encoded = if ty == ParamType::Infer {
                    param.encode(&mut out)?
                } else {
                    out.parameter = Some(index);
                    param.encode_for(ty, &mut out)?.for_type(ty, Some(index))?
                };
                encoded.finish(start, buffer);
                if encoded.format == PostgresFormat::Text
                    && let Some(bytes) = encoded.bytes(buffer)
                {
                    validate_text(bytes)?;
                }
                Ok(encoded)
            })();
            if result.is_err() {
                buffer.clear();
            }
            *slot = result?;
        }
        Ok(parameters)
    }

    pub(super) fn as_slice(&self) -> &[EncodedParameter<'a>] {
        self.inline.get(..self.len).unwrap_or(&self.overflow)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    struct Generated<'a> {
        bytes: &'a [u8],
        calls: &'a Cell<usize>,
    }

    impl ToSql for Generated<'_> {
        fn encode<'a>(
            &'a self,
            out: &mut ParameterBuffer<'_>,
        ) -> Result<EncodedParameter<'a>, Error> {
            self.calls.set(self.calls.get() + 1);
            out.write(self.bytes)?;
            out.write(b"!")?;
            Ok(EncodedParameter::written(
                ParamType::Blob,
                PostgresFormat::Binary,
            ))
        }
    }

    #[test]
    fn typed_parameter_encoding_retags_inferred_values_and_preserves_borrowing() {
        let mut storage = Vec::new();
        let mut out = ParameterBuffer::new(&mut storage);
        let text = "Ada".to_owned();
        let value = Some(&text);
        let encoded = value.encode_for(types::VarChar, &mut out).unwrap();
        assert_eq!(encoded.ty, types::VarChar);
        assert_eq!(encoded.bytes(&[]).unwrap().as_ptr(), text.as_ptr());
        assert!(value.encode_for(types::Integer, &mut out).is_err());

        let value = Param::Text(ParamType::Infer, "23");
        let encoded = value.encode_for(types::Oid, &mut out).unwrap();
        assert_eq!(encoded.ty, types::Oid);
        assert_eq!(encoded.format, PostgresFormat::Text);
        assert_eq!(encoded.bytes(&[]), Some(b"23".as_slice()));

        let null = None::<String>;
        let encoded = null.encode_for(types::VarChar, &mut out).unwrap();
        assert_eq!(encoded.ty, types::VarChar);
        assert_eq!(encoded.bytes(&[]), None);
        let encoded = null.encode_for(ParamType::Infer, &mut out).unwrap();
        assert_eq!(encoded.ty, types::Text);
    }

    #[test]
    fn uuid_encodes_in_network_byte_order() {
        let value = 0x1234_5678_90ab_4cde_8f01_2345_6789_abcd_u128;
        let mut buffer = Vec::new();
        let parameters = Parameters::new(&[&value], Some(&[types::Uuid]), &mut buffer).unwrap();
        let encoded = &parameters.as_slice()[0];
        assert_eq!(encoded.ty, types::Uuid);
        assert_eq!(encoded.format, PostgresFormat::Binary);
        assert_eq!(encoded.bytes(&buffer), Some(value.to_be_bytes().as_slice()));
    }

    #[test]
    fn prepared_parameters_keep_indexed_errors_and_accept_explicit_codec_context() {
        struct BoundNull(Option<i16>);

        impl ToSql for BoundNull {
            fn encode<'a>(
                &'a self,
                out: &mut ParameterBuffer<'_>,
            ) -> Result<EncodedParameter<'a>, Error> {
                self.0.encode_for(types::Integer, out)
            }
        }

        let expected = &[types::Uuid, types::Integer];
        let mut buffer = Vec::new();
        for value in [&5_i16 as &dyn ToSql, &None::<i16>] {
            assert!(matches!(
                Parameters::new(&[&0_u128 as &dyn ToSql, value], Some(expected), &mut buffer),
                Err(Error::Postgres(PostgresError::ParameterType {
                    parameter: 1,
                    expected: ParamType::Integer,
                    actual: ParamType::SmallInt,
                }))
            ));
            assert!(buffer.is_empty());
        }

        let parameters = Parameters::new(
            &[&0_u128 as &dyn ToSql, &BoundNull(None)],
            Some(expected),
            &mut buffer,
        )
        .unwrap();
        assert_eq!(parameters.as_slice()[1].ty, types::Integer);
        assert_eq!(parameters.as_slice()[1].bytes(&buffer), None);
    }

    #[test]
    fn generated_and_borrowed_payloads_survive_later_buffer_growth() {
        let calls = Cell::new(0);
        let first = Generated {
            bytes: b"first",
            calls: &calls,
        };
        let large = [0xab; 512];
        let last = Generated {
            bytes: &large,
            calls: &calls,
        };
        let borrowed = b"borrowed".as_slice();
        let mut values: [&dyn ToSql; INLINE_PARAMETERS + 1] = [&borrowed; INLINE_PARAMETERS + 1];
        values[0] = &first;
        values[INLINE_PARAMETERS] = &last;
        let mut buffer = Vec::with_capacity(8);

        let parameters = Parameters::new(&values, None, &mut buffer).unwrap();
        let [first, middle @ .., last] = parameters.as_slice() else {
            panic!("expected generated values on both ends");
        };
        assert_eq!(calls.get(), 2);
        assert_eq!(middle.len(), INLINE_PARAMETERS - 1);
        assert_eq!(first.bytes(&buffer), Some(b"first!".as_slice()));
        assert!(
            middle
                .iter()
                .all(|param| std::ptr::eq(param.bytes(&buffer).unwrap(), borrowed))
        );
        let last = last.bytes(&buffer).unwrap();
        assert_eq!(&last[..512], &large);
        assert_eq!(&last[512..], b"!");
    }

    #[cfg(feature = "postgres-array")]
    #[test]
    fn array_elements_frame_generated_and_borrowed_payloads() {
        struct Element<'a> {
            writes: &'a [&'a [u8]],
            encoded: EncodedParameter<'a>,
        }

        impl ToSql for Element<'_> {
            fn encode<'a>(
                &'a self,
                out: &mut ParameterBuffer<'_>,
            ) -> Result<EncodedParameter<'a>, Error> {
                for bytes in self.writes {
                    out.write(bytes)?;
                }
                Ok(self.encoded)
            }
        }

        let ty = ParamType::Blob;
        let written = EncodedParameter::written(ty, PostgresFormat::Binary);
        for (writes, encoded, is_null, expected) in [
            (
                &[b"a".as_slice(), b"bc"][..],
                written,
                false,
                b"\0\0\0\x03abc".as_slice(),
            ),
            (&[][..], written, false, b"\0\0\0\0".as_slice()),
            (
                &[b"unused".as_slice()][..],
                EncodedParameter::binary(ty, Some(b"used")),
                false,
                b"\0\0\0\x04used".as_slice(),
            ),
            (
                &[b"unused".as_slice()][..],
                EncodedParameter::null(ty),
                true,
                b"\xff\xff\xff\xff".as_slice(),
            ),
        ] {
            let mut buffer = vec![0xab];
            let mut out = ParameterBuffer::new(&mut buffer);
            assert_eq!(
                out.write_element(&Element { writes, encoded }, ty).unwrap(),
                is_null
            );
            assert_eq!(buffer[0], 0xab);
            assert_eq!(&buffer[1..], expected);
        }

        let mut buffer = vec![0xab];
        let mut out = ParameterBuffer::new(&mut buffer);
        let text = Element {
            writes: &[b"text"],
            encoded: EncodedParameter::written(ty, PostgresFormat::Text),
        };
        assert!(matches!(
            out.write_element(&text, ty),
            Err(Error::InvalidInput(
                "PostgreSQL array elements must use binary encoding"
            ))
        ));
        assert_eq!(buffer, [0xab]);
    }
}
