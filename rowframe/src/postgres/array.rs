use super::{EncodedParameter, ParamType, ParameterBuffer, PostgresFormat, ToSql, types};
use crate::{Error, Field, FieldFormat, FromSql};

const MAX_DIMENSIONS: usize = 6;
const INVALID_WIRE: Error = Error::DecodeField { target: "PgArray" };
const INVALID_SHAPE: Error = Error::InvalidInput("invalid PostgreSQL array dimensions");

/// The length and first subscript of one PostgreSQL array dimension.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgArrayDimension {
    /// Number of elements along this dimension.
    pub len: usize,
    /// First PostgreSQL subscript, usually `1`.
    pub lower_bound: i32,
}

/// A PostgreSQL array in binary wire format, with values in row-major order.
///
/// Use `PgArray<Option<T>>` to preserve SQL NULL elements and
/// `Option<PgArray<T>>` to permit a SQL NULL array. An empty array has zero
/// dimensions. A `Vec<u8>` outside `PgArray` remains a `bytea` value.
///
/// The element must have a codec for its PostgreSQL type. User-defined arrays
/// require the server's array and element OIDs for encoding and qualified
/// element type metadata for decoding. Text-format results are unsupported.
///
/// With the `serde` feature, serialization emits nested sequences. PostgreSQL
/// lower bounds are retained by this type and omitted from those sequences.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PgArray<T> {
    dimensions: Vec<PgArrayDimension>,
    elements: Vec<T>,
}

impl<T> PgArray<T> {
    /// Create an array with the specified shape and flat row-major elements.
    ///
    /// Nonempty arrays have up to six dimensions, each with positive length.
    /// The product of the lengths must equal the number of supplied elements.
    ///
    /// # Example
    ///
    /// ```
    /// use rowframe::postgres::{PgArray, PgArrayDimension};
    ///
    /// let values = PgArray::with_dimensions(
    ///     vec![PgArrayDimension { len: 3, lower_bound: 0 }],
    ///     vec![Some(2_i32), None, Some(5)],
    /// )?;
    /// assert_eq!(values.dimensions()[0].lower_bound, 0);
    /// assert_eq!(values.elements()[1], None);
    /// # Ok::<(), rowframe::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] for an invalid shape or element count.
    pub fn with_dimensions(
        dimensions: Vec<PgArrayDimension>,
        elements: Vec<T>,
    ) -> Result<Self, Error> {
        if element_count(&dimensions) != Some(elements.len()) {
            return Err(INVALID_SHAPE);
        }
        Ok(Self {
            dimensions,
            elements,
        })
    }

    /// Borrow the shape, from the outermost to the innermost dimension.
    pub fn dimensions(&self) -> &[PgArrayDimension] {
        &self.dimensions
    }

    /// Borrow the flat row-major elements.
    pub fn elements(&self) -> &[T] {
        &self.elements
    }

    /// Consume the array and take its flat row-major elements.
    pub fn into_elements(self) -> Vec<T> {
        self.elements
    }
}

impl<T> From<Vec<T>> for PgArray<T> {
    /// Create a one-dimensional array with a lower bound of `1`.
    /// An empty vector creates a zero-dimensional array.
    fn from(elements: Vec<T>) -> Self {
        let dimensions = if elements.is_empty() {
            Vec::new()
        } else {
            vec![PgArrayDimension {
                len: elements.len(),
                lower_bound: 1,
            }]
        };
        Self {
            dimensions,
            elements,
        }
    }
}

/// A borrowed, one-dimensional PostgreSQL array parameter.
///
/// Pass `PgArrayRef(&ids)` to a query such as `WHERE id = ANY($1)`. Elements
/// are encoded directly into parameter storage without allocating a vector
/// of values or dimensions. An empty slice encodes an empty array.
/// For array results or nonstandard bounds use [`PgArray`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PgArrayRef<'a, T>(pub &'a [T]);

impl<T: ToSql> ToSql for PgArrayRef<'_, T> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        self.encode_for(ParamType::Infer, out)
    }

    fn encode_for<'a>(
        &'a self,
        ty: ParamType,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'a>, Error> {
        let dimension = PgArrayDimension {
            len: self.0.len(),
            lower_bound: 1,
        };
        let dimensions = if self.0.is_empty() {
            &[][..]
        } else {
            std::slice::from_ref(&dimension)
        };
        encode_array(dimensions, self.0, ty, out)
    }

    fn sql_type() -> ParamType {
        PgArray::<T>::sql_type()
    }
}

impl<T: ToSql> ToSql for PgArray<T> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        self.encode_for(ParamType::Infer, out)
    }

    fn encode_for<'a>(
        &'a self,
        ty: ParamType,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'a>, Error> {
        encode_array(&self.dimensions, &self.elements, ty, out)
    }

    fn sql_type() -> ParamType {
        types::array_type(T::sql_type()).map_or(ParamType::Infer, |(ty, _)| ty)
    }
}

fn encode_array<'a, T: ToSql>(
    dimensions: &[PgArrayDimension],
    elements: &'a [T],
    ty: ParamType,
    out: &mut ParameterBuffer<'_>,
) -> Result<EncodedParameter<'a>, Error> {
    let (ty, element_type) = match out.array_types() {
        Some((array_type, element_type)) if ty == ParamType::Infer || ty == array_type => {
            (array_type, element_type)
        }
        _ => {
            let ty = if ty == ParamType::Infer {
                PgArray::<T>::sql_type()
            } else {
                ty
            };
            let element_type = types::array_element(ty).ok_or(Error::InvalidInput(
                "PostgreSQL array parameter requires a built-in array type or a resolved type pair",
            ))?;
            (ty, element_type)
        }
    };
    let start = out.position();
    if let Err(error) = write_binary(dimensions, elements, element_type, out) {
        out.truncate(start);
        return Err(error);
    }
    Ok(EncodedParameter::written(ty, PostgresFormat::Binary))
}

fn write_binary<T: ToSql>(
    dimensions: &[PgArrayDimension],
    elements: &[T],
    element_type: ParamType,
    out: &mut ParameterBuffer<'_>,
) -> Result<(), Error> {
    element_count(dimensions).ok_or(INVALID_SHAPE)?;

    let count = dimensions.len();
    let mut header = [0; 12 + 8 * MAX_DIMENSIONS];
    let header = &mut header[..12 + 8 * count];
    header[..4].copy_from_slice(&(count as i32).to_be_bytes());
    header[8..12].copy_from_slice(&types::oid(element_type).to_be_bytes());
    let (words, _) = header[12..].as_chunks_mut::<8>();
    for (dim, words) in dimensions.iter().zip(words) {
        // The dimension lengths have already been checked by element_count.
        words[..4].copy_from_slice(&(dim.len as i32).to_be_bytes());
        words[4..].copy_from_slice(&dim.lower_bound.to_be_bytes());
    }
    out.write(header)?;
    let flags = out.position() - header.len() + 4;

    let mut has_nulls = false;
    for element in elements {
        has_nulls |= out.write_element(element, element_type)?;
    }
    if has_nulls {
        out.overwrite(flags, &1_i32.to_be_bytes());
    }
    Ok(())
}

impl<'row, T: FromSql<'row>> TryFrom<Field<'row>> for PgArray<T> {
    type Error = Error;

    fn try_from(field: Field<'row>) -> Result<Self, Error> {
        Self::from_sql(field)
    }
}

impl<'row, T: FromSql<'row>> FromSql<'row> for PgArray<T> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        decode(field, None)
    }

    fn from_sql_typed(field: Field<'row>, postgres_type: &str) -> Result<Self, Error> {
        decode(field, Some(postgres_type))
    }
}

fn decode<'row, T: FromSql<'row>>(
    field: Field<'row>,
    postgres_type: Option<&str>,
) -> Result<PgArray<T>, Error> {
    let mut bytes = field.as_bytes().ok_or(Error::NullField)?;
    if field.format() != FieldFormat::Binary {
        return Err(Error::Unsupported("PostgreSQL text array decoding"));
    }

    let dimensions_count =
        usize::try_from(i32::from_be_bytes(read_word(&mut bytes)?)).map_err(|_| INVALID_WIRE)?;
    if dimensions_count > MAX_DIMENSIONS {
        return Err(INVALID_WIRE);
    }
    let has_nulls = match i32::from_be_bytes(read_word(&mut bytes)?) {
        0 => false,
        1 => true,
        _ => return Err(INVALID_WIRE),
    };
    let oid = u32::from_be_bytes(read_word(&mut bytes)?);
    let element_name = decode_element_name(oid, postgres_type).ok_or(INVALID_WIRE)?;

    let mut dimensions = Vec::new();
    dimensions.try_reserve_exact(dimensions_count)?;
    for _ in 0..dimensions_count {
        let len = usize::try_from(i32::from_be_bytes(read_word(&mut bytes)?))
            .map_err(|_| INVALID_WIRE)?;
        let lower_bound = i32::from_be_bytes(read_word(&mut bytes)?);
        dimensions.push(PgArrayDimension { len, lower_bound });
    }

    let count = element_count(&dimensions).ok_or(INVALID_WIRE)?;
    if count > bytes.len() / size_of::<i32>() {
        return Err(INVALID_WIRE);
    }

    // Grow with successfully decoded elements instead of reserving from a wire count.
    let mut elements = Vec::new();
    for _ in 0..count {
        let len = i32::from_be_bytes(read_word(&mut bytes)?);
        let value = if len == -1 && has_nulls {
            None
        } else {
            let len = usize::try_from(len).map_err(|_| INVALID_WIRE)?;
            let (value, remainder) = bytes.split_at_checked(len).ok_or(INVALID_WIRE)?;
            bytes = remainder;
            Some(value)
        };
        let value = T::from_sql_typed(Field::new(value, FieldFormat::Binary), element_name)?;
        elements.try_reserve(1)?;
        elements.push(value);
    }
    if !bytes.is_empty() {
        return Err(INVALID_WIRE);
    }

    Ok(PgArray {
        dimensions,
        elements,
    })
}

fn element_count(dimensions: &[PgArrayDimension]) -> Option<usize> {
    if dimensions.is_empty() {
        return Some(0);
    }
    if dimensions.len() > MAX_DIMENSIONS {
        return None;
    }
    let count = dimensions.iter().try_fold(1_i32, |count, dim| {
        let len = i32::try_from(dim.len).ok().filter(|&len| len > 0)?;
        // PostgreSQL requires the one-past-the-end subscript to fit an i32.
        dim.lower_bound.checked_add(len)?;
        count.checked_mul(len)
    })?;
    usize::try_from(count).ok()
}

fn read_word(bytes: &mut &[u8]) -> Result<[u8; 4], Error> {
    let (word, remainder) = bytes.split_first_chunk().ok_or(INVALID_WIRE)?;
    *bytes = remainder;
    Ok(*word)
}

fn decode_element_name(oid: u32, postgres_type: Option<&str>) -> Option<&str> {
    if let Some((_, name)) = types::array_type(types::from_oid(oid)) {
        return postgres_type
            .is_none_or(|array| builtin_element_name(array) == Some(name))
            .then_some(name);
    }
    if oid == 0 || types::name(oid).is_some() {
        return None;
    }

    let postgres_type = postgres_type?;
    let element = array_base_name(postgres_type.trim())?;
    let (schema, rest) = split_identifier(element)?;
    let (_, rest) = split_identifier(rest.strip_prefix('.')?)?;
    if !rest.is_empty() {
        return None;
    }
    if matches!(schema, "pg_catalog" | "\"pg_catalog\"")
        && let Some(name) = builtin_element_name(postgres_type)
        && (types::is_catalog_name(name)
            || name.strip_prefix('_').is_some_and(types::is_catalog_name))
    {
        return None;
    }
    Some(element)
}

fn split_identifier(input: &str) -> Option<(&str, &str)> {
    if let Some(mut quoted) = input.strip_prefix('"') {
        while let Some((_, rest)) = quoted.split_once('"') {
            if let Some(rest) = rest.strip_prefix('"') {
                quoted = rest;
            } else {
                let name = &input[..input.len() - rest.len()];
                return (name.len() > 2 && !name.contains('\0')).then_some((name, rest));
            }
        }
        return None;
    }

    let (&first, rest) = input.as_bytes().split_first()?;
    if !(first.is_ascii_alphabetic() || first == b'_' || !first.is_ascii()) {
        return None;
    }
    let end = rest
        .iter()
        .position(|&byte| {
            byte.is_ascii() && !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'$')
        })
        .map_or(input.len(), |end| end + 1);
    Some(input.split_at(end))
}

fn array_base_name(name: &str) -> Option<&str> {
    let mut element = name.strip_suffix("[]")?.trim_end();
    while let Some(name) = element.strip_suffix("[]") {
        element = name.trim_end();
    }
    Some(element)
}

fn builtin_element_name(postgres_type: &str) -> Option<&str> {
    let name = postgres_type.trim();
    let name = name
        .strip_prefix("pg_catalog.")
        .or_else(|| name.strip_prefix("\"pg_catalog\"."))
        .unwrap_or(name);
    if let Some(element) = name.strip_prefix('_')
        && !name.ends_with("[]")
    {
        return Some(element);
    }

    let element = array_base_name(name)?;
    let (base, suffix) = if let Some((base, modifier)) = element.split_once('(') {
        let (_, suffix) = modifier.split_once(')')?;
        (base.trim_end(), suffix.trim())
    } else {
        (element, "")
    };
    Some(match (base, suffix) {
        ("boolean", "") => "bool",
        ("smallint", "") => "int2",
        ("integer", "") => "int4",
        ("bigint", "") => "int8",
        ("real", "") => "float4",
        ("double precision", "") => "float8",
        ("decimal", "") => "numeric",
        ("character", "") => "bpchar",
        ("character varying", "") => "varchar",
        ("bit varying", "") => "varbit",
        ("time without time zone", "") | ("time", "without time zone") => "time",
        ("time with time zone", "") | ("time", "with time zone") => "timetz",
        ("timestamp without time zone", "") | ("timestamp", "without time zone") => "timestamp",
        ("timestamp with time zone", "") | ("timestamp", "with time zone") => "timestamptz",
        (_, "") => base
            .strip_prefix('"')
            .and_then(|name| name.strip_suffix('"'))
            .unwrap_or(base),
        _ => return None,
    })
}

#[cfg(feature = "serde")]
impl<T: serde::Serialize> serde::Serialize for PgArray<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ArraySlice {
            dimensions: self.dimensions(),
            elements: self.elements(),
        }
        .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
struct ArraySlice<'a, T> {
    dimensions: &'a [PgArrayDimension],
    elements: &'a [T],
}

#[cfg(feature = "serde")]
impl<T: serde::Serialize> serde::Serialize for ArraySlice<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;

        let [outer, inner @ ..] = self.dimensions else {
            return self.elements.serialize(serializer);
        };
        if inner.is_empty() {
            return self.elements.serialize(serializer);
        }

        let mut sequence = serializer.serialize_seq(Some(outer.len))?;
        for elements in self.elements.chunks_exact(self.elements.len() / outer.len) {
            sequence.serialize_element(&ArraySlice {
                dimensions: inner,
                elements,
            })?;
        }
        sequence.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::param::Parameters;

    #[test]
    fn round_trips_dimensions_bounds_and_nulls() {
        let array = PgArray::with_dimensions(
            vec![
                PgArrayDimension {
                    len: 2,
                    lower_bound: -4,
                },
                PgArrayDimension {
                    len: 2,
                    lower_bound: 5,
                },
            ],
            vec![Some(-1_i32), None, Some(2), Some(5)],
        )
        .unwrap();
        let mut buffer = Vec::new();
        let parameters = Parameters::new(&[&array], None, &mut buffer).unwrap();
        let parameter = &parameters.as_slice()[0];
        assert_eq!(parameter.ty, types::IntegerArray);
        assert_eq!(parameter.format, PostgresFormat::Binary);
        let bytes = parameter.bytes(&buffer).unwrap();
        let words = [2, 1, 23, 2, -4, 2, 5, 4, -1, -1, 4, 2, 4, 5];
        assert_eq!(bytes, encode_words(&words));

        let field = Field::new(Some(bytes), FieldFormat::Binary);
        assert_eq!(PgArray::try_from(field).unwrap(), array);
        assert_eq!(
            PgArray::from_sql_typed(field, "pg_catalog._int4").unwrap(),
            array
        );
        assert_eq!(
            PgArray::from_sql_typed(field, "integer[][]").unwrap(),
            array
        );
        assert!(PgArray::<Option<i32>>::from_sql_typed(field, "bigint[]").is_err());
        assert!(matches!(
            PgArray::<i32>::try_from(field),
            Err(Error::NullField)
        ));
    }

    #[test]
    fn borrowed_slices_match_owned_array_wire_bytes() {
        for values in [&[][..], &[Some(7_i64), None, Some(-42)][..]] {
            let mut bytes = Vec::new();
            let borrowed = PgArrayRef(values);
            let owned = PgArray::from(values.to_vec());
            let params =
                Parameters::new(&[&borrowed as &dyn ToSql, &owned], None, &mut bytes).unwrap();
            let [a, b] = params.as_slice() else {
                unreachable!()
            };
            assert_eq!(a.ty, types::BigIntArray);
            assert_eq!(a.bytes(&bytes), b.bytes(&bytes));
        }
    }

    #[test]
    fn encodes_fresh_arrays_with_inferred_and_explicit_types() {
        let array = PgArray::from(vec!["one", "", "三"]);
        let mut buffer = Vec::new();
        let parameters =
            Parameters::new(&[&array], Some(&[types::VarCharArray]), &mut buffer).unwrap();
        let parameter = &parameters.as_slice()[0];
        assert_eq!(parameter.ty, types::VarCharArray);
        let bytes = parameter.bytes(&buffer).unwrap();
        assert_eq!(bytes[8..12], types::oid(types::VarChar).to_be_bytes());
        let field = Field::new(Some(bytes), FieldFormat::Binary);
        let decoded = PgArray::<&str>::from_sql_typed(field, "character varying(3)[]").unwrap();
        assert_eq!(decoded, array);
        assert!(std::ptr::eq(
            decoded.elements()[0].as_bytes(),
            &bytes[24..27]
        ));

        let empty = PgArray::from(Vec::<i32>::new());
        let parameters = Parameters::new(&[&empty], None, &mut buffer).unwrap();
        let bytes = parameters.as_slice()[0].bytes(&buffer).unwrap();
        assert_eq!(bytes, encode_words(&[0, 0, 23]));
        assert_eq!(
            PgArray::try_from(Field::new(Some(bytes), FieldFormat::Binary)).unwrap(),
            empty
        );
    }

    #[test]
    fn keeps_bytea_as_a_scalar_element() {
        let values = PgArray::from(vec![vec![0_u8, 1, 2], vec![]]);
        let mut buffer = Vec::new();
        let parameters = Parameters::new(&[&values], None, &mut buffer).unwrap();
        let parameter = &parameters.as_slice()[0];
        assert_eq!(parameter.ty, types::ByteaArray);
        let bytes = parameter.bytes(&buffer).unwrap();
        let field = Field::new(Some(bytes), FieldFormat::Binary);
        assert_eq!(PgArray::try_from(field).unwrap(), values);
    }

    #[test]
    fn failed_element_encoding_rolls_back_array_bytes() {
        let mut buffer = vec![0xab];
        let mut out = ParameterBuffer::new(&mut buffer);
        let array = PgArray::from(vec!["valid", "invalid\0"]);
        assert!(matches!(
            array.encode(&mut out),
            Err(Error::InvalidInput(_))
        ));
        assert_eq!(buffer, [0xab]);
    }

    #[test]
    fn generated_element_can_delegate_to_an_array_encoder() {
        struct Delegating(PgArray<Option<i32>>);

        impl ToSql for Delegating {
            fn encode<'a>(
                &'a self,
                out: &mut ParameterBuffer<'_>,
            ) -> Result<EncodedParameter<'a>, Error> {
                out.encode_array(&self.0, types::IntegerArray, types::Integer)
            }
        }

        let element = Delegating(PgArray::from(vec![None]));
        let mut buffer = Vec::new();
        let mut out = ParameterBuffer::new(&mut buffer);
        assert!(!out.write_element(&element, types::IntegerArray).unwrap());
        assert_eq!(buffer, encode_words(&[24, 1, 1, 23, 1, 1, -1]));
    }

    #[test]
    fn custom_elements_use_resolved_oids_and_borrow_with_qualified_metadata() {
        const ELEMENT: ParamType = types::from_oid(62_000);
        const ARRAY: ParamType = types::from_oid(62_001);
        const ELEMENT_NAME: &str = r#""App.Schema"."Booking""State""#;
        const ARRAY_NAME: &str = r#""App.Schema"."Booking""State"[]"#;

        #[derive(Debug, PartialEq, Eq)]
        struct Label<'a>(&'a str);

        impl ToSql for Label<'_> {
            fn encode<'a>(
                &'a self,
                _: &mut ParameterBuffer<'_>,
            ) -> Result<EncodedParameter<'a>, Error> {
                Ok(EncodedParameter::binary(
                    ParamType::Infer,
                    Some(self.0.as_bytes()),
                ))
            }
        }

        impl<'a> FromSql<'a> for Label<'a> {
            fn from_sql(_: Field<'a>) -> Result<Self, Error> {
                Err(INVALID_WIRE)
            }

            fn from_sql_typed(field: Field<'a>, postgres_type: &str) -> Result<Self, Error> {
                assert_eq!(postgres_type, ELEMENT_NAME);
                <&str>::from_sql(field).map(Self)
            }
        }

        struct Delegating<T>(T);

        impl<T: ToSql> ToSql for Delegating<T> {
            fn encode<'a>(
                &'a self,
                out: &mut ParameterBuffer<'_>,
            ) -> Result<EncodedParameter<'a>, Error> {
                self.0.encode(out)
            }
        }

        struct Resolved<'a>(&'a dyn ToSql);

        impl ToSql for Resolved<'_> {
            fn encode<'a>(
                &'a self,
                out: &mut ParameterBuffer<'_>,
            ) -> Result<EncodedParameter<'a>, Error> {
                out.encode_array(self.0, ARRAY, ELEMENT)
            }
        }

        let array = PgArray::with_dimensions(
            vec![PgArrayDimension {
                len: 2,
                lower_bound: -7,
            }],
            vec![Some(Label("confirmed")), None],
        )
        .unwrap();
        let value = Some(Delegating(&array));
        let null = None::<PgArray<Label<'_>>>;
        let resolved = Resolved(&value);
        let resolved_null = Resolved(&null);
        let mut buffer = Vec::new();
        let parameters = Parameters::new(&[&resolved, &resolved_null], None, &mut buffer).unwrap();
        let [parameter, null_parameter] = parameters.as_slice() else {
            panic!("expected two parameters");
        };
        assert_eq!(parameter.ty, ARRAY);
        assert_eq!(null_parameter.ty, ARRAY);
        assert_eq!(null_parameter.bytes(&buffer), None);
        assert_eq!(parameter.format, PostgresFormat::Binary);
        let bytes = parameter.bytes(&buffer).unwrap();
        let mut expected = encode_words(&[1, 1, 62_000, 2, -7, 9]);
        expected.extend_from_slice(b"confirmed");
        expected.extend_from_slice(&(-1_i32).to_be_bytes());
        assert_eq!(bytes, expected);
        let field = Field::new(Some(bytes), FieldFormat::Binary);
        let decoded = PgArray::<Option<Label<'_>>>::from_sql_typed(field, ARRAY_NAME).unwrap();
        assert_eq!(decoded, array);
        assert!(std::ptr::eq(
            decoded.elements()[0].as_ref().unwrap().0.as_bytes(),
            &bytes[24..33]
        ));

        assert!(PgArray::<&str>::from_sql(field).is_err());
        for name in [
            "booking_state[]",
            "app._booking_state",
            r#""app.booking_state"[]"#,
            "app.booking_state.extra[]",
            "pg_catalog.int4[]",
            r#""pg_catalog"."int4"[]"#,
        ] {
            assert!(PgArray::<Option<&str>>::from_sql_typed(field, name).is_err());
        }
    }

    #[test]
    fn rejects_unresolved_and_inconsistent_array_oids() {
        let array_type = types::from_oid(62_000);
        let element_type = types::from_oid(62_001);
        let mut bytes = vec![0xab];
        let mut out = ParameterBuffer::new(&mut bytes);
        let value = PgArray::from(Vec::<i32>::new());
        assert!(value.encode_for(array_type, &mut out).is_err());
        for (array, element) in [
            (ParamType::Infer, element_type),
            (array_type, ParamType::Infer),
            (array_type, array_type),
            (array_type, types::Integer),
            (types::Integer, element_type),
            (types::IntegerArray, element_type),
            (types::IntegerArray, types::SmallInt),
        ] {
            assert!(out.encode_array(&value, array, element).is_err());
        }
        assert!(out.encode_array(&value, array_type, element_type).is_ok());
        assert!(value.encode_for(array_type, &mut out).is_err());
        assert!(value.encode(&mut out).is_ok());
        let before_failure = out.position();
        let text = PgArray::from(vec![crate::postgres::Param::Text(ParamType::Infer, "text")]);
        assert!(out.encode_array(&text, array_type, element_type).is_err());
        assert_eq!(out.position(), before_failure);
        assert!(text.encode_for(array_type, &mut out).is_err());
    }

    #[cfg(feature = "json")]
    #[test]
    fn round_trips_arrays_of_json_and_jsonb() {
        let array = PgArray::from(vec![Some(serde_json::json!({ "ok": true })), None]);
        let mut buffer = Vec::new();
        for (ty, element, name) in [
            (types::JsonArray, types::Json, "json[]"),
            (types::JsonbArray, types::Jsonb, "jsonb[]"),
        ] {
            let parameters = Parameters::new(&[&array], Some(&[ty]), &mut buffer).unwrap();
            let parameter = &parameters.as_slice()[0];
            let bytes = parameter.bytes(&buffer).unwrap();
            assert_eq!(bytes[8..12], types::oid(element).to_be_bytes());
            let field = Field::new(Some(bytes), FieldFormat::Binary);
            assert_eq!(PgArray::from_sql_typed(field, name).unwrap(), array);
        }
    }

    #[test]
    fn rejects_malformed_binary_array_framing() {
        for words in [
            &[1, 0][..],                       // truncated header
            &[-1, 0, 23],                      // negative dimensions count
            &[7, 0, 23],                       // too many dimensions
            &[0, 2, 23],                       // invalid flags
            &[0, 0, 0],                        // invalid element OID
            &[0, 0, 23, 1],                    // trailing bytes
            &[1, 0, 23, 1],                    // truncated dimension
            &[1, 0, 23, -1, 1],                // negative dimension length
            &[1, 0, 23, 0, 1],                 // noncanonical empty array
            &[1, 0, 23, 1, i32::MAX, 4, 2],    // bounds overflow
            &[2, 0, 23, 40_000, 1, 90_000, 1], // element count overflow
            &[1, 0, 23, i32::MAX, -1, 4, 2],   // count exceeds framed data
            &[1, 0, 23, 1, 1, -2],             // invalid length sentinel
            &[1, 0, 23, 1, 1, -1],             // NULL contradicts the header
            &[1, 0, 23, 1, 1, i32::MAX, 1],    // truncated oversized element
            &[1, 0, 23, 1, 1, 4, 1, 1],        // bytes after last element
        ] {
            let bytes = encode_words(words);
            let field = Field::new(Some(&bytes), FieldFormat::Binary);
            assert!(
                matches!(
                    PgArray::<Option<i32>>::try_from(field),
                    Err(Error::DecodeField { target: "PgArray" })
                ),
                "accepted {words:?}"
            );
        }

        let field = Field::new(Some(b"{1,2}"), FieldFormat::Text);
        assert!(matches!(
            PgArray::<i32>::try_from(field),
            Err(Error::Unsupported(_))
        ));
        let null = Field::new(None, FieldFormat::Binary);
        assert!(matches!(
            PgArray::<i32>::try_from(null),
            Err(Error::NullField)
        ));
        assert_eq!(Option::<PgArray<i32>>::try_from(null).unwrap(), None);
    }

    #[test]
    fn rejects_invalid_constructor_shapes() {
        let dim = PgArrayDimension {
            len: 2,
            lower_bound: 1,
        };
        assert!(PgArray::with_dimensions(vec![dim], vec![1_i32]).is_err());
        assert!(PgArray::with_dimensions(vec![], vec![1_i32]).is_err());
        assert!(
            PgArray::<i32>::with_dimensions(vec![PgArrayDimension { len: 0, ..dim }], vec![])
                .is_err()
        );
        assert!(PgArray::<i32>::with_dimensions(vec![dim; MAX_DIMENSIONS + 1], vec![]).is_err());
    }

    #[cfg(all(feature = "serde", feature = "json"))]
    #[test]
    fn serializes_nested_sequences_in_row_major_order() {
        let array = PgArray::with_dimensions(
            vec![
                PgArrayDimension {
                    len: 2,
                    lower_bound: -4,
                },
                PgArrayDimension {
                    len: 3,
                    lower_bound: 5,
                },
            ],
            vec![Some(1), Some(2), None, Some(3), None, Some(4)],
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&array).unwrap(),
            "[[1,2,null],[3,null,4]]"
        );
        let empty = PgArray::<i32>::from(Vec::new());
        assert_eq!(serde_json::to_string(&empty).unwrap(), "[]");
    }

    fn encode_words(words: &[i32]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_be_bytes()).collect()
    }
}
