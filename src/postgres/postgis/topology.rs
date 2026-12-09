use std::fmt;

use super::super::{EncodedParameter, ParamType, ParameterBuffer, PgArray, ToSql, types};
use super::composite::{Composite, encode_text};
use crate::{Error, Field, FieldFormat, FromSql};

const INTEGER_OID: u32 = types::oid(ParamType::Integer);
const BIGINT_OID: u32 = types::oid(ParamType::BigInt);
const VARCHAR_OID: u32 = types::oid(types::VarChar);

/// A `topology.topogeometry` reference to a feature in a topology layer.
/// Decodes IDs from both the legacy `integer` and the current `bigint` format.
/// Binds in PostgreSQL's text parameter format when SQL resolves the type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TopoGeometry {
    /// Identifier of the topology.
    pub topology_id: i32,
    /// Identifier of the layer within the topology.
    pub layer_id: i32,
    /// Identifier of the feature within the layer.
    pub id: i64,
    /// PostGIS code for point (1), line (2), polygon (3), or collection (4).
    pub geometry_type: i32,
}

impl FromSql<'_> for TopoGeometry {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 4, "TopoGeometry")?;
        let value = Self {
            topology_id: integer32(record.next(Some(INTEGER_OID))?)?,
            layer_id: integer32(record.next(Some(INTEGER_OID))?)?,
            id: integer(record.next_with_oid()?)?,
            geometry_type: integer32(record.next(Some(INTEGER_OID))?)?,
        };
        record.finish()?;
        Ok(value)
    }
}

impl ToSql for TopoGeometry {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        // PostgreSQL chooses the installed TopoGeometry ID width when parsing.
        encode_text(
            &format_args!(
                "({},{},{},{})",
                self.topology_id, self.layer_id, self.id, self.geometry_type
            ),
            out,
        )
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for TopoGeometry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut value = serializer.serialize_struct("TopoGeometry", 4)?;
        value.serialize_field("topology_id", &self.topology_id)?;
        value.serialize_field("layer_id", &self.layer_id)?;
        value.serialize_field("id", &self.id)?;
        value.serialize_field("geometry_type", &self.geometry_type)?;
        value.end()
    }
}

/// A `topology.topoelement` domain value.
/// A pair identifies a primitive and its type, or a child feature and its layer.
/// PostGIS also accepts an empty array and NULLs within the pair.
/// Decodes binary array results and binds in PostgreSQL's text parameter format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TopoElement {
    /// An empty domain array, represented by `{}` in PostgreSQL.
    Empty,
    /// The two slots of a nonempty domain array.
    Pair {
        /// Primitive or child feature ID. A negative ID can identify a reversed edge.
        id: Option<i64>,
        /// Primitive type or child layer ID.
        element_type: Option<i64>,
    },
}

impl TopoElement {
    /// Construct a pair with both the ID and its type present.
    pub const fn new(id: i64, element_type: i64) -> Self {
        Self::Pair {
            id: Some(id),
            element_type: Some(element_type),
        }
    }
}

impl FromSql<'_> for TopoElement {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let array = decode_array(field, "TopoElement")?;
        match array.dimensions() {
            [] => Ok(Self::Empty),
            [dimension] if dimension.len == 2 && dimension.lower_bound == 1 => Ok(Self::Pair {
                id: array.elements()[0],
                element_type: array.elements()[1],
            }),
            _ => Err(Error::DecodeField {
                target: "TopoElement",
            }),
        }
    }
}

impl ToSql for TopoElement {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        match *self {
            Self::Empty => Ok(EncodedParameter::text(ParamType::Infer, Some("{}"))),
            Self::Pair { id, element_type } => encode_text(
                &format_args!("{{{},{}}}", ArrayMember(id), ArrayMember(element_type)),
                out,
            ),
        }
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for TopoElement {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::Empty => serde::Serialize::serialize(&[0_i64; 0], serializer),
            Self::Pair { id, element_type } => {
                serde::Serialize::serialize(&[id, element_type], serializer)
            }
        }
    }
}

/// A `topology.topoelementarray` domain value.
/// Stores its integer values in row-major order with the original dimensions,
/// lower bounds, and NULLs. Typical values have one row per [`TopoElement`].
/// Decodes binary array results and binds in PostgreSQL's text parameter format.
/// With `serde`, serializes using [`PgArray`]'s nested sequences.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TopoElementArray(PgArray<Option<i64>>);

impl TopoElementArray {
    /// Borrow the underlying PostgreSQL array, including its dimensions.
    pub const fn as_array(&self) -> &PgArray<Option<i64>> {
        &self.0
    }

    /// Take ownership of the underlying PostgreSQL array.
    pub fn into_array(self) -> PgArray<Option<i64>> {
        self.0
    }
}

impl TryFrom<PgArray<Option<i64>>> for TopoElementArray {
    type Error = Error;

    /// Wrap an array with the shape accepted by the PostGIS domain.
    fn try_from(array: PgArray<Option<i64>>) -> Result<Self, Error> {
        match array.dimensions() {
            [] | [_] => Ok(Self(array)),
            [_, inner] if i64::from(inner.lower_bound) + inner.len as i64 == 3 => Ok(Self(array)),
            _ => Err(Error::InvalidInput(
                "invalid PostGIS TopoElementArray shape",
            )),
        }
    }
}

impl FromSql<'_> for TopoElementArray {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        Self::try_from(decode_array(field, "TopoElementArray")?).map_err(|_| Error::DecodeField {
            target: "TopoElementArray",
        })
    }
}

impl ToSql for TopoElementArray {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        encode_text(self, out)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for TopoElementArray {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.0, serializer)
    }
}

impl fmt::Display for TopoElementArray {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let dimensions = self.0.dimensions();
        if dimensions.iter().any(|dim| dim.lower_bound != 1) {
            for dim in dimensions {
                let upper_bound = i64::from(dim.lower_bound) + dim.len as i64 - 1;
                write!(f, "[{}:{}]", dim.lower_bound, upper_bound)?;
            }
            f.write_str("=")?;
        }
        let values = self.0.elements();
        match dimensions {
            [_, inner] => {
                f.write_str("{")?;
                for (index, row) in values.chunks_exact(inner.len).enumerate() {
                    if index != 0 {
                        f.write_str(",")?;
                    }
                    write_array_members(f, row)?;
                }
                f.write_str("}")
            }
            _ => write_array_members(f, values),
        }
    }
}

/// A `topology.getfaceedges_returntype` result from `ST_GetFaceEdges`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GetFaceEdgesResult {
    /// One-based position in the traversal of the face.
    pub sequence: i32,
    /// Signed edge ID. The sign indicates traversal direction.
    pub edge: i64,
}

impl FromSql<'_> for GetFaceEdgesResult {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 2, "GetFaceEdgesResult")?;
        let value = Self {
            sequence: integer32(record.next(Some(INTEGER_OID))?)?,
            edge: integer(record.next_with_oid()?)?,
        };
        record.finish()?;
        Ok(value)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for GetFaceEdgesResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut value = serializer.serialize_struct("GetFaceEdgesResult", 2)?;
        value.serialize_field("sequence", &self.sequence)?;
        value.serialize_field("edge", &self.edge)?;
        value.end()
    }
}

/// A `topology.validatetopology_returntype` result from `ValidateTopology`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ValidateTopologyResult<'row> {
    /// PostGIS diagnostic message, borrowed from the result field.
    pub error: &'row str,
    /// Primary topology object ID, when supplied by the diagnostic.
    pub id1: Option<i64>,
    /// Secondary topology object ID, when supplied by the diagnostic.
    pub id2: Option<i64>,
}

#[cfg(feature = "serde")]
impl serde::Serialize for ValidateTopologyResult<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut value = serializer.serialize_struct("ValidateTopologyResult", 3)?;
        value.serialize_field("error", self.error)?;
        value.serialize_field("id1", &self.id1)?;
        value.serialize_field("id2", &self.id2)?;
        value.end()
    }
}

impl<'row> FromSql<'row> for ValidateTopologyResult<'row> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 3, "ValidateTopologyResult")?;
        let value = Self {
            error: <&str>::from_sql(record.next(Some(VARCHAR_OID))?)?,
            id1: optional_integer(record.next_with_oid()?)?,
            id2: optional_integer(record.next_with_oid()?)?,
        };
        record.finish()?;
        Ok(value)
    }
}

macro_rules! try_from_field {
    ($($target:ty),+ $(,)?) => {
        $(
            impl<'row> TryFrom<Field<'row>> for $target {
                type Error = Error;

                fn try_from(field: Field<'row>) -> Result<Self, Error> {
                    Self::from_sql(field)
                }
            }
        )+
    };
}

try_from_field!(
    TopoGeometry,
    TopoElement,
    TopoElementArray,
    GetFaceEdgesResult,
    ValidateTopologyResult<'row>,
);

fn decode_array(field: Field<'_>, target: &'static str) -> Result<PgArray<Option<i64>>, Error> {
    let bytes = field.as_bytes().ok_or(Error::NullField)?;
    if field.format() != FieldFormat::Binary {
        return Err(Error::Unsupported("PostgreSQL text array decoding"));
    }
    let oid = bytes
        .get(8..12)
        .and_then(|word| word.try_into().ok())
        .map(u32::from_be_bytes);
    if !matches!(oid, Some(INTEGER_OID | BIGINT_OID)) {
        return Err(Error::DecodeField { target });
    }
    PgArray::from_sql(field)
}

fn integer(field: (Option<u32>, Field<'_>)) -> Result<i64, Error> {
    optional_integer(field)?.ok_or(Error::NullField)
}

fn integer32(field: Field<'_>) -> Result<i32, Error> {
    let bytes = field.as_bytes().ok_or(Error::NullField)?;
    match field.format() {
        FieldFormat::Binary => bytes
            .try_into()
            .map(i32::from_be_bytes)
            .map_err(|_| Error::DecodeField { target: "i32" }),
        FieldFormat::Text => i32::from_sql(field),
    }
}

fn optional_integer((oid, field): (Option<u32>, Field<'_>)) -> Result<Option<i64>, Error> {
    const INVALID_INTEGER: Error = Error::DecodeField {
        target: "PostGIS topology ID",
    };
    let width = match oid {
        Some(INTEGER_OID) => Some(size_of::<i32>()),
        Some(BIGINT_OID) => Some(size_of::<i64>()),
        None => None,
        Some(_) => return Err(INVALID_INTEGER),
    };
    if let (Some(bytes), Some(width)) = (field.as_bytes(), width)
        && bytes.len() != width
    {
        return Err(INVALID_INTEGER);
    }
    Option::<i64>::from_sql(field)
}

struct ArrayMember(Option<i64>);

impl fmt::Display for ArrayMember {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("NULL"),
        }
    }
}

fn write_array_members(f: &mut fmt::Formatter<'_>, values: &[Option<i64>]) -> fmt::Result {
    f.write_str("{")?;
    for (index, &value) in values.iter().enumerate() {
        if index != 0 {
            f.write_str(",")?;
        }
        write!(f, "{}", ArrayMember(value))?;
    }
    f.write_str("}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::{PgArrayDimension, param::Parameters};

    #[test]
    fn decodes_legacy_and_wide_geometry_and_edge_ids() {
        let topology_id = 1_i32.to_be_bytes();
        let layer_id = 2_i32.to_be_bytes();
        let geometry_type = 3_i32.to_be_bytes();
        for (oid, bytes, id) in [
            (INTEGER_OID, 4_i32.to_be_bytes().as_slice(), 4),
            (
                BIGINT_OID,
                5_000_000_000_i64.to_be_bytes().as_slice(),
                5_000_000_000,
            ),
        ] {
            let value = record(&[
                (INTEGER_OID, Some(&topology_id)),
                (INTEGER_OID, Some(&layer_id)),
                (oid, Some(bytes)),
                (INTEGER_OID, Some(&geometry_type)),
            ]);
            assert_eq!(
                TopoGeometry::from_sql(binary(&value)).unwrap(),
                TopoGeometry {
                    topology_id: 1,
                    layer_id: 2,
                    id,
                    geometry_type: 3,
                }
            );
            let edge = record(&[(INTEGER_OID, Some(&topology_id)), (oid, Some(bytes))]);
            assert_eq!(
                GetFaceEdgesResult::from_sql(binary(&edge)).unwrap(),
                GetFaceEdgesResult {
                    sequence: 1,
                    edge: id
                }
            );
        }
    }

    #[test]
    fn validation_result_borrows_the_message_and_retains_null_ids() {
        let message = b"edge not simple";
        let id = (-5_000_000_000_i64).to_be_bytes();
        let bytes = record(&[
            (VARCHAR_OID, Some(message)),
            (BIGINT_OID, Some(&id)),
            (BIGINT_OID, None),
        ]);
        let result = ValidateTopologyResult::from_sql(binary(&bytes)).unwrap();
        assert_eq!(result.error, "edge not simple");
        assert!(std::ptr::eq(
            result.error.as_bytes(),
            &bytes[12..12 + message.len()]
        ));
        assert_eq!(result.id1, Some(-5_000_000_000));
        assert_eq!(result.id2, None);
    }

    #[test]
    fn decodes_text_composite_results_with_nullable_validation_ids() {
        let field = Field::new(Some(b"(1,2,5000000000,3)"), FieldFormat::Text);
        assert_eq!(
            TopoGeometry::from_sql(field).unwrap(),
            TopoGeometry {
                topology_id: 1,
                layer_id: 2,
                id: 5_000_000_000,
                geometry_type: 3,
            }
        );
        let field = Field::new(Some(b"(\"edge not simple\",,5)"), FieldFormat::Text);
        assert_eq!(
            ValidateTopologyResult::from_sql(field).unwrap(),
            ValidateTopologyResult {
                error: "edge not simple",
                id1: None,
                id2: Some(5),
            }
        );
    }

    #[test]
    fn rejects_incorrect_integer_oids_and_payload_widths() {
        let sequence = 1_i32.to_be_bytes();
        for (oid, value) in [
            (VARCHAR_OID, Some(sequence.as_slice())),
            (BIGINT_OID, Some(sequence.as_slice())),
            (INTEGER_OID, None),
        ] {
            let bytes = record(&[(INTEGER_OID, Some(&sequence)), (oid, value)]);
            assert!(GetFaceEdgesResult::from_sql(binary(&bytes)).is_err());
        }
    }

    #[test]
    fn decodes_topology_domain_arrays_at_both_integer_widths() {
        let legacy = PgArray::from(vec![-3_i32, 2]);
        let wide = PgArray::from(vec![-5_000_000_000_i64, 2]);
        let nullable = PgArray::from(vec![None, Some(2_i64)]);
        let empty = PgArray::from(Vec::<i64>::new());
        let mut buffer = Vec::new();
        for (array, expected) in [
            (&legacy as &dyn ToSql, TopoElement::new(-3, 2)),
            (&wide, TopoElement::new(-5_000_000_000, 2)),
            (
                &nullable,
                TopoElement::Pair {
                    id: None,
                    element_type: Some(2),
                },
            ),
            (&empty, TopoElement::Empty),
        ] {
            let parameters = Parameters::new(&[array], None, &mut buffer).unwrap();
            let bytes = parameters.as_slice()[0].bytes(&buffer).unwrap();
            assert_eq!(TopoElement::from_sql(binary(bytes)).unwrap(), expected);
        }
        let unrelated = PgArray::from(vec![1_f64, 2.0]);
        let parameters = Parameters::new(&[&unrelated], None, &mut buffer).unwrap();
        let bytes = parameters.as_slice()[0].bytes(&buffer).unwrap();
        assert!(TopoElement::from_sql(binary(bytes)).is_err());
        assert!(TopoElementArray::from_sql(binary(bytes)).is_err());
    }

    #[test]
    fn retains_all_topology_array_dimensions_and_binds_cast_ready_text() {
        let array = unusual_array();
        let geometry = TopoGeometry {
            topology_id: 1,
            layer_id: 2,
            id: 5_000_000_000,
            geometry_type: 3,
        };
        let element = TopoElement::Pair {
            id: None,
            element_type: Some(2),
        };
        let mut buffer = Vec::new();
        let parameters = Parameters::new(&[array.as_array()], None, &mut buffer).unwrap();
        let bytes = parameters.as_slice()[0].bytes(&buffer).unwrap();
        assert_eq!(TopoElementArray::from_sql(binary(bytes)).unwrap(), array);
        assert!(TopoElement::from_sql(binary(bytes)).is_err());

        let values: [&dyn ToSql; 4] = [&geometry, &element, &array, &TopoElement::Empty];
        let declared = [ParamType::from_code(42_000); 4];
        let parameters = Parameters::new(&values, Some(&declared), &mut buffer).unwrap();
        let texts = [
            "(1,2,5000000000,3)",
            "{NULL,2}",
            "[0:1][0:2]={{NULL,-1,5000000000},{-3,4,NULL}}",
            "{}",
        ];
        for (parameter, text) in parameters.as_slice().iter().zip(texts) {
            assert_eq!(parameter.format, FieldFormat::Text);
            assert_eq!(parameter.ty, declared[0]);
            assert_eq!(parameter.bytes(&buffer), Some(text.as_bytes()));
        }
    }

    #[cfg(all(feature = "json", feature = "serde"))]
    #[test]
    fn serializes_domain_arrays_and_validation_results() {
        assert_eq!(serde_json::to_string(&TopoElement::Empty).unwrap(), "[]");
        assert_eq!(
            serde_json::to_string(&TopoElement::new(-5, 2)).unwrap(),
            "[-5,2]"
        );
        assert_eq!(
            serde_json::to_string(&unusual_array()).unwrap(),
            "[[null,-1,5000000000],[-3,4,null]]"
        );
        let validation = ValidateTopologyResult {
            error: "edge not simple",
            id1: Some(5_000_000_000),
            id2: None,
        };
        assert_eq!(
            serde_json::to_string(&validation).unwrap(),
            r#"{"error":"edge not simple","id1":5000000000,"id2":null}"#
        );
    }

    fn unusual_array() -> TopoElementArray {
        let array = PgArray::with_dimensions(
            vec![
                PgArrayDimension {
                    len: 2,
                    lower_bound: 0,
                },
                PgArrayDimension {
                    len: 3,
                    lower_bound: 0,
                },
            ],
            vec![None, Some(-1), Some(5_000_000_000), Some(-3), Some(4), None],
        )
        .unwrap();
        TopoElementArray::try_from(array).unwrap()
    }

    fn binary(bytes: &[u8]) -> Field<'_> {
        Field::new(Some(bytes), FieldFormat::Binary)
    }

    fn record(fields: &[(u32, Option<&[u8]>)]) -> Vec<u8> {
        let mut bytes = (fields.len() as i32).to_be_bytes().to_vec();
        for (oid, value) in fields {
            bytes.extend_from_slice(&oid.to_be_bytes());
            let len = value.map_or(-1, |value| value.len() as i32);
            bytes.extend_from_slice(&len.to_be_bytes());
            if let Some(value) = value {
                bytes.extend_from_slice(value);
            }
        }
        bytes
    }
}
