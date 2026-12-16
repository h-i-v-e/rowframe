use std::fmt;

use crate::{Error, Field, FieldFormat, FromSql};

use super::super::{EncodedParameter, ParameterBuffer, ToSql};
use super::GeometryRef;
use super::composite::{Composite, encode_text, read_word};

/// A two-dimensional PostGIS `box2d`, as returned by `ST_Extent`.
///
/// PostgreSQL sends and receives this type in text format. Serde represents
/// nonfinite coordinates with their PostgreSQL string spellings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Box2d {
    /// Minimum X coordinate.
    pub xmin: f64,
    /// Minimum Y coordinate.
    pub ymin: f64,
    /// Maximum X coordinate.
    pub xmax: f64,
    /// Maximum Y coordinate.
    pub ymax: f64,
}

impl Box2d {
    /// Create a box from its lower and upper corners.
    pub const fn new(xmin: f64, ymin: f64, xmax: f64, ymax: f64) -> Self {
        Self {
            xmin,
            ymin,
            xmax,
            ymax,
        }
    }
}

impl fmt::Display for Box2d {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BOX({} {},{} {})",
            self.xmin, self.ymin, self.xmax, self.ymax
        )
    }
}

impl ToSql for Box2d {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        encode_text(self, out)
    }

    fn null_format() -> FieldFormat {
        FieldFormat::Text
    }
}

impl FromSql<'_> for Box2d {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let ([xmin, ymin], [xmax, ymax]) = box_corners(field, "BOX(", "Box2d")?;
        Ok(Self::new(xmin, ymin, xmax, ymax))
    }
}

impl TryFrom<Field<'_>> for Box2d {
    type Error = Error;

    fn try_from(field: Field<'_>) -> Result<Self, Error> {
        Self::from_sql(field)
    }
}

/// A three-dimensional PostGIS `box3d`, as returned by `ST_3DExtent`.
///
/// PostgreSQL sends and receives this type in text format, which carries the
/// coordinates of both corners. Serde represents nonfinite coordinates with
/// their PostgreSQL string spellings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Box3d {
    /// Minimum X coordinate.
    pub xmin: f64,
    /// Minimum Y coordinate.
    pub ymin: f64,
    /// Minimum Z coordinate.
    pub zmin: f64,
    /// Maximum X coordinate.
    pub xmax: f64,
    /// Maximum Y coordinate.
    pub ymax: f64,
    /// Maximum Z coordinate.
    pub zmax: f64,
}

impl Box3d {
    /// Create a box from its lower and upper corners.
    pub const fn new(xmin: f64, ymin: f64, zmin: f64, xmax: f64, ymax: f64, zmax: f64) -> Self {
        Self {
            xmin,
            ymin,
            zmin,
            xmax,
            ymax,
            zmax,
        }
    }
}

impl fmt::Display for Box3d {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "BOX3D({} {} {},{} {} {})",
            self.xmin, self.ymin, self.zmin, self.xmax, self.ymax, self.zmax
        )
    }
}

impl ToSql for Box3d {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        encode_text(self, out)
    }

    fn null_format() -> FieldFormat {
        FieldFormat::Text
    }
}

impl FromSql<'_> for Box3d {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let ([xmin, ymin, zmin], [xmax, ymax, zmax]) = box_corners(field, "BOX3D(", "Box3d")?;
        Ok(Self::new(xmin, ymin, zmin, xmax, ymax, zmax))
    }
}

impl TryFrom<Field<'_>> for Box3d {
    type Error = Error;

    fn try_from(field: Field<'_>) -> Result<Self, Error> {
        Self::from_sql(field)
    }
}

fn box_corners<const N: usize>(
    field: Field<'_>,
    prefix: &str,
    target: &'static str,
) -> Result<([f64; N], [f64; N]), Error> {
    let bytes = field.as_bytes().ok_or(Error::NullField)?;
    if field.format() != FieldFormat::Text {
        return Err(Error::Unsupported("PostGIS binary box decoding"));
    }

    let error = || Error::DecodeField { target };
    let (minimum, maximum) = std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.strip_prefix(prefix))
        .and_then(|text| text.strip_suffix(')'))
        .and_then(|text| text.split_once(','))
        .ok_or_else(error)?;
    Ok((
        coordinates(minimum).ok_or_else(error)?,
        coordinates(maximum).ok_or_else(error)?,
    ))
}

fn coordinates<const N: usize>(text: &str) -> Option<[f64; N]> {
    let mut words = text.split_ascii_whitespace();
    let mut coordinates = [0.0; N];
    for value in &mut coordinates {
        *value = words.next()?.parse().ok()?;
    }
    words.next().is_none().then_some(coordinates)
}

const GEOMETRY_DUMP: &str = "GeometryDump";
const GEOMETRY_PATH: Error = Error::DecodeField {
    target: "GeometryPath",
};
const INTEGER_ARRAY_OID: u32 = 1007;
const INTEGER_OID: u32 = 23;
const INTEGER_WIDTH: i32 = 4;

/// A PostGIS `geometry_dump` from functions such as `ST_Dump`.
///
/// Both the integer path and the geometry borrow from the row's payload.
/// The fields must both be present, and a nonempty path must be a one-dimensional
/// array with a lower bound of one. Binding uses the PostgreSQL text format.
#[derive(Clone, Copy, Debug)]
pub struct GeometryDump<'row> {
    /// The position of this geometry in the source geometry.
    pub path: GeometryPath<'row>,
    /// The geometry at this path.
    pub geom: GeometryRef<'row>,
}

impl<'row> GeometryDump<'row> {
    /// Compose a dump from an integer path and geometry.
    pub const fn new(path: GeometryPath<'row>, geom: GeometryRef<'row>) -> Self {
        Self { path, geom }
    }
}

impl fmt::Display for GeometryDump<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "(\"{}\",{})", self.path, self.geom)
    }
}

impl ToSql for GeometryDump<'_> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        encode_text(self, out)
    }
}

impl<'row> FromSql<'row> for GeometryDump<'row> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 2, GEOMETRY_DUMP)?;
        let path = GeometryPath::decode(record.next(Some(INTEGER_ARRAY_OID))?)?;
        let geom = GeometryRef::from_sql(record.next(None)?)?;
        record.finish()?;
        Ok(Self::new(path, geom))
    }
}

impl<'row> TryFrom<Field<'row>> for GeometryDump<'row> {
    type Error = Error;

    fn try_from(field: Field<'row>) -> Result<Self, Error> {
        Self::from_sql(field)
    }
}

/// The integer indices in a PostGIS geometry dump path.
///
/// A path is empty for a simple geometry and otherwise holds one-based
/// indices into each nested collection, ring, segment, or coordinate sequence.
#[derive(Clone, Copy)]
pub struct GeometryPath<'row> {
    data: PathData<'row>,
    len: usize,
}

#[derive(Clone, Copy)]
enum PathData<'row> {
    Binary(&'row [u8]),
    Text(&'row str),
    Values(&'row [i32]),
}

impl<'row> GeometryPath<'row> {
    /// Create a path that borrows native Rust integers.
    pub const fn new(indices: &'row [i32]) -> Self {
        Self {
            data: PathData::Values(indices),
            len: indices.len(),
        }
    }

    /// Return the number of indices.
    pub const fn len(self) -> usize {
        self.len
    }

    /// Return whether the path has no indices.
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }

    /// Iterate through the indices in order.
    pub fn iter(self) -> impl ExactSizeIterator<Item = i32> + 'row {
        let mut data = self.data;
        (0..self.len).map(move |_| match &mut data {
            PathData::Binary(bytes) => {
                let (element, rest) = bytes.split_at(8);
                *bytes = rest;
                i32::from_be_bytes(element[4..].try_into().expect("validated integer width"))
            }
            PathData::Text(text) => {
                let (word, rest) = text.split_once(',').unwrap_or((text, ""));
                *text = rest;
                word.parse().expect("validated path integer")
            }
            PathData::Values(values) => {
                let (&value, rest) = values.split_first().expect("validated path length");
                *values = rest;
                value
            }
        })
    }

    fn decode(field: Field<'row>) -> Result<Self, Error> {
        let bytes = field.as_bytes().ok_or(Error::NullField)?;
        match field.format() {
            FieldFormat::Binary => Self::from_binary(bytes),
            FieldFormat::Text => Self::from_text(bytes),
        }
    }

    fn from_binary(mut bytes: &'row [u8]) -> Result<Self, Error> {
        let dimensions = path_int(&mut bytes)?;
        if path_int(&mut bytes)? != 0 || path_int(&mut bytes)? as u32 != INTEGER_OID {
            return Err(GEOMETRY_PATH);
        }
        if dimensions == 0 && bytes.is_empty() {
            return Ok(Self::new(&[]));
        }
        if dimensions != 1 {
            return Err(GEOMETRY_PATH);
        }
        let len = usize::try_from(path_int(&mut bytes)?).map_err(|_| GEOMETRY_PATH)?;
        let lower_bound = path_int(&mut bytes)?;
        let (elements, remainder) = bytes.as_chunks::<8>();
        if lower_bound != 1 || len == 0 || elements.len() != len || !remainder.is_empty() {
            return Err(GEOMETRY_PATH);
        }
        let element_width = INTEGER_WIDTH.to_be_bytes();
        if elements
            .iter()
            .any(|chunk| !chunk.starts_with(&element_width))
        {
            return Err(GEOMETRY_PATH);
        }
        Ok(Self {
            data: PathData::Binary(bytes),
            len,
        })
    }

    fn from_text(bytes: &'row [u8]) -> Result<Self, Error> {
        let text = std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| text.strip_prefix('{'))
            .and_then(|text| text.strip_suffix('}'))
            .ok_or(GEOMETRY_PATH)?;
        if text.is_empty() {
            return Ok(Self::new(&[]));
        }
        let len = text.split(',').try_fold(0, |count, word| {
            word.parse::<i32>()
                .map(|_| count + 1)
                .map_err(|_| GEOMETRY_PATH)
        })?;
        Ok(Self {
            data: PathData::Text(text),
            len,
        })
    }
}

fn path_int(bytes: &mut &[u8]) -> Result<i32, Error> {
    read_word(bytes)
        .map(i32::from_be_bytes)
        .ok_or(GEOMETRY_PATH)
}

impl PartialEq for GeometryPath<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl Eq for GeometryPath<'_> {}

impl fmt::Debug for GeometryPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl fmt::Display for GeometryPath<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("{")?;
        for (index, value) in self.iter().enumerate() {
            if index != 0 {
                f.write_str(",")?;
            }
            write!(f, "{value}")?;
        }
        f.write_str("}")
    }
}

#[cfg(feature = "serde")]
mod serde_impl {
    use super::{Box2d, Box3d, GeometryDump, GeometryPath};
    use serde::{Serialize, Serializer, ser::SerializeStruct};

    struct Ordinate(f64);

    impl Serialize for Ordinate {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let value = self.0;
            if value.is_finite() {
                return serializer.serialize_f64(value);
            }
            serializer.serialize_str(if value.is_nan() {
                "NaN"
            } else if value.is_sign_negative() {
                "-Infinity"
            } else {
                "Infinity"
            })
        }
    }

    impl Serialize for Box2d {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut output = serializer.serialize_struct("Box2d", 4)?;
            output.serialize_field("xmin", &Ordinate(self.xmin))?;
            output.serialize_field("ymin", &Ordinate(self.ymin))?;
            output.serialize_field("xmax", &Ordinate(self.xmax))?;
            output.serialize_field("ymax", &Ordinate(self.ymax))?;
            output.end()
        }
    }

    impl Serialize for Box3d {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut output = serializer.serialize_struct("Box3d", 6)?;
            output.serialize_field("xmin", &Ordinate(self.xmin))?;
            output.serialize_field("ymin", &Ordinate(self.ymin))?;
            output.serialize_field("zmin", &Ordinate(self.zmin))?;
            output.serialize_field("xmax", &Ordinate(self.xmax))?;
            output.serialize_field("ymax", &Ordinate(self.ymax))?;
            output.serialize_field("zmax", &Ordinate(self.zmax))?;
            output.end()
        }
    }

    impl Serialize for GeometryPath<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_seq(self.iter())
        }
    }

    impl Serialize for GeometryDump<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut output = serializer.serialize_struct("GeometryDump", 2)?;
            output.serialize_field("path", &self.path)?;
            output.serialize_field("geom", &self.geom)?;
            output.end()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::param::Parameters;
    use super::*;

    const BOX2D: &[u8] = b"BOX(-1.5 2,4 5)";
    const BOX3D: &[u8] = b"BOX3D(-1.5 2 3,4 5 6)";
    const DUMP_TEXT: &[u8] = b"(\"{1,1,2}\",010100000000000000000008400000000000001040)";

    #[test]
    fn boxes_decode_and_bind_in_text_format() {
        let box2d = Box2d::from_sql(Field::new(Some(BOX2D), FieldFormat::Text)).unwrap();
        let box3d = Box3d::from_sql(Field::new(Some(BOX3D), FieldFormat::Text)).unwrap();
        assert_eq!(box2d, Box2d::new(-1.5, 2.0, 4.0, 5.0));
        assert_eq!(box3d, Box3d::new(-1.5, 2.0, 3.0, 4.0, 5.0, 6.0));

        let mut buffer = Vec::new();
        let inputs: [&dyn ToSql; 2] = [&box2d, &box3d];
        let parameters = Parameters::new(&inputs, None, &mut buffer).unwrap();
        for (parameter, bytes) in parameters.as_slice().iter().zip([BOX2D, BOX3D]) {
            assert_eq!(parameter.format, FieldFormat::Text);
            assert_eq!(parameter.bytes(&buffer), Some(bytes));
        }
        let nulls: [&dyn ToSql; 2] = [&None::<Box2d>, &None::<Box3d>];
        let parameters = Parameters::new(&nulls, None, &mut buffer).unwrap();
        for parameter in parameters.as_slice() {
            assert_eq!(parameter.format, FieldFormat::Text);
            assert_eq!(parameter.bytes(&buffer), None);
        }

        let non_finite = Field::new(
            Some(b"BOX(-Infinity NaN,Infinity 1e-100)"),
            FieldFormat::Text,
        );
        let non_finite = Box2d::from_sql(non_finite).unwrap();
        assert_eq!(non_finite.xmin, f64::NEG_INFINITY);
        assert!(non_finite.ymin.is_nan());
        assert_eq!(non_finite.xmax, f64::INFINITY);
        assert_eq!(non_finite.ymax, 1e-100);
        assert!(Box2d::from_sql(Field::new(Some(BOX2D), FieldFormat::Binary)).is_err());
        assert!(Box2d::from_sql(Field::new(Some(BOX3D), FieldFormat::Text)).is_err());
    }

    #[test]
    fn geometry_dump_borrows_nested_geometry_and_validates_the_binary_path() {
        fn decode(bytes: &[u8]) -> Result<GeometryDump<'_>, Error> {
            GeometryDump::from_sql(Field::new(Some(bytes), FieldFormat::Binary))
        }

        // PostgreSQL 17/PostGIS 3.6.4 record_send(ST_Dump(...)).
        let wire = "00000002000003ef0000001c0000000100000000000000170000000100000001000000040000000200004006000000190101000020e610000000000000000008400000000000001040";
        let (pairs, remainder) = wire.as_bytes().as_chunks::<2>();
        assert!(remainder.is_empty());
        let mut bytes: Vec<_> = pairs
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect();
        let dump = decode(&bytes).unwrap();
        assert_eq!(dump.path, GeometryPath::new(&[2]));
        assert_eq!(dump.geom.srid(), Some(4326));
        assert_eq!(dump.geom.as_ewkb().unwrap().as_ptr(), bytes[48..].as_ptr());
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        bytes[35] = 3; // Invalid length prefix of the sole path element.
        assert!(decode(&bytes).is_err());
    }

    #[test]
    fn geometry_dump_text_preserves_path_and_binding() {
        let dump = GeometryDump::from_sql(Field::new(Some(DUMP_TEXT), FieldFormat::Text)).unwrap();
        assert_eq!(dump.path, GeometryPath::new(&[1, 1, 2]));
        assert_eq!(dump.geom.point().unwrap().x, 3.0);
        assert_eq!(
            dump.geom.as_hex_ewkb().unwrap().as_bytes().as_ptr(),
            DUMP_TEXT[11..].as_ptr(),
        );
        let mut buffer = Vec::new();
        let parameters = Parameters::new(&[&dump], None, &mut buffer).unwrap();
        let parameter = &parameters.as_slice()[0];
        assert_eq!(parameter.format, FieldFormat::Text);
        assert_eq!(parameter.bytes(&buffer), Some(DUMP_TEXT));
    }

    #[cfg(all(feature = "serde", feature = "json"))]
    #[test]
    fn serialize_box_coordinates_and_nested_geometry_dump() {
        let bounds = Box2d::new(f64::NEG_INFINITY, 2.0, f64::INFINITY, f64::NAN);
        assert_eq!(
            serde_json::to_value(bounds).unwrap(),
            serde_json::json!({"xmin": "-Infinity", "ymin": 2.0, "xmax": "Infinity", "ymax": "NaN"}),
        );
        let dump = GeometryDump::from_sql(Field::new(Some(DUMP_TEXT), FieldFormat::Text)).unwrap();
        let value = serde_json::to_value(dump).unwrap();
        assert_eq!(value["path"], serde_json::json!([1, 1, 2]));
        assert_eq!(value["geom"]["coordinates"], serde_json::json!([3.0, 4.0]));
    }
}
