use std::{fmt, iter::FusedIterator, str};

use crate::{Error, Field, FieldFormat, FromSql};

use crate::postgres::{EncodedParameter, ParamType, ParameterBuffer, ToSql};

mod nurbs;
#[cfg(feature = "serde")]
#[path = "geometry/serde.rs"]
mod serde_impl;
mod shapes;

pub use nurbs::{ControlPoint, ControlPoints, Knots};
#[cfg(feature = "serde")]
pub use serde_impl::GeoJson;
pub use shapes::*;

const Z_FLAG: u32 = 0x8000_0000;
const M_FLAG: u32 = 0x4000_0000;
const SRID_FLAG: u32 = 0x2000_0000;
// Bound recursive decoding and serialization for externally supplied WKB.
const MAX_DEPTH: usize = 128;

/// A concrete PostGIS geometry type.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum GeometryType {
    /// A single position or an empty point.
    Point,
    /// An ordered path of straight segments.
    LineString,
    /// A surface bounded by an exterior ring and optional interior rings.
    Polygon,
    /// A collection of points.
    MultiPoint,
    /// A collection of line strings.
    MultiLineString,
    /// A collection of polygons.
    MultiPolygon,
    /// A collection whose child geometries can have different types.
    GeometryCollection,
    /// A path made of circular arcs defined by overlapping triples of positions.
    CircularString,
    /// A connected path composed of straight or circular sections.
    CompoundCurve,
    /// A surface whose boundary rings can contain curves.
    CurvePolygon,
    /// A collection of curves, including linear and circular paths.
    MultiCurve,
    /// A collection of surfaces that may have curved boundaries.
    MultiSurface,
    /// A surface composed of polygonal faces.
    PolyhedralSurface,
    /// A triangulated irregular network of triangle faces.
    Tin,
    /// A surface bounded by a single triangular ring.
    Triangle,
    /// A non-uniform rational B-spline curve with control points and knots.
    NurbsCurve,
}

impl GeometryType {
    const fn from_code(code: u32) -> Option<Self> {
        Some(match code {
            1 => Self::Point,
            2 => Self::LineString,
            3 => Self::Polygon,
            4 => Self::MultiPoint,
            5 => Self::MultiLineString,
            6 => Self::MultiPolygon,
            7 => Self::GeometryCollection,
            8 => Self::CircularString,
            9 => Self::CompoundCurve,
            // PostGIS 1.5 used 13 and 14 for CurvePolygon and MultiCurve.
            10 | 13 => Self::CurvePolygon,
            11 | 14 => Self::MultiCurve,
            12 => Self::MultiSurface,
            15 => Self::PolyhedralSurface,
            16 => Self::Tin,
            17 => Self::Triangle,
            21 => Self::NurbsCurve,
            _ => return None,
        })
    }

    /// The spatial type name used in serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Point => "Point",
            Self::LineString => "LineString",
            Self::Polygon => "Polygon",
            Self::MultiPoint => "MultiPoint",
            Self::MultiLineString => "MultiLineString",
            Self::MultiPolygon => "MultiPolygon",
            Self::GeometryCollection => "GeometryCollection",
            Self::CircularString => "CircularString",
            Self::CompoundCurve => "CompoundCurve",
            Self::CurvePolygon => "CurvePolygon",
            Self::MultiCurve => "MultiCurve",
            Self::MultiSurface => "MultiSurface",
            Self::PolyhedralSurface => "PolyhedralSurface",
            Self::Tin => "TIN",
            Self::Triangle => "Triangle",
            Self::NurbsCurve => "NURBSCurve",
        }
    }

    const fn layout(self) -> Layout {
        match self {
            Self::Point => Layout::Point,
            Self::LineString | Self::CircularString => Layout::Coordinates,
            Self::Polygon | Self::Triangle => Layout::Rings,
            Self::NurbsCurve => Layout::NurbsCurve,
            _ => Layout::Geometries,
        }
    }

    fn accepts_child(self, child: Self) -> bool {
        match self {
            Self::MultiPoint => child == Self::Point,
            Self::MultiLineString => child == Self::LineString,
            Self::MultiPolygon | Self::PolyhedralSurface => child == Self::Polygon,
            Self::GeometryCollection => true,
            Self::CompoundCurve => {
                matches!(
                    child,
                    Self::LineString | Self::CircularString | Self::NurbsCurve
                )
            }
            Self::CurvePolygon | Self::MultiCurve => {
                matches!(
                    child,
                    Self::LineString
                        | Self::CircularString
                        | Self::CompoundCurve
                        | Self::NurbsCurve
                )
            }
            Self::MultiSurface => matches!(child, Self::Polygon | Self::CurvePolygon),
            Self::Tin => child == Self::Triangle,
            _ => false,
        }
    }
}

/// The ordinates present in a PostGIS geometry.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Dimensions {
    /// Two spatial ordinates, X and Y.
    Xy,
    /// X and Y plus an elevation Z.
    Xyz,
    /// X and Y plus a measure M.
    Xym,
    /// X and Y with both elevation Z and measure M.
    Xyzm,
}

impl Dimensions {
    const fn new(z: bool, m: bool) -> Self {
        match (z, m) {
            (false, false) => Self::Xy,
            (true, false) => Self::Xyz,
            (false, true) => Self::Xym,
            (true, true) => Self::Xyzm,
        }
    }

    /// The dimensional label used in serialization.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Xy => "XY",
            Self::Xyz => "XYZ",
            Self::Xym => "XYM",
            Self::Xyzm => "XYZM",
        }
    }

    /// Whether a Z ordinate is present.
    pub const fn has_z(self) -> bool {
        matches!(self, Self::Xyz | Self::Xyzm)
    }

    /// Whether a measure ordinate is present.
    pub const fn has_m(self) -> bool {
        matches!(self, Self::Xym | Self::Xyzm)
    }

    fn read_coordinate(self, order: ByteOrder, source: &mut Source<'_>) -> Option<Coordinate> {
        let mut read = || source.read().map(|bytes| order.f64(bytes));
        Some(Coordinate {
            x: read()?,
            y: read()?,
            z: if self.has_z() { Some(read()?) } else { None },
            m: if self.has_m() { Some(read()?) } else { None },
        })
    }

    const fn coordinate_size(self) -> usize {
        match self {
            Self::Xy => 16,
            Self::Xyz | Self::Xym => 24,
            Self::Xyzm => 32,
        }
    }
}

/// A position in the coordinate order used by EWKB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coordinate {
    /// First spatial ordinate in the geometry’s coordinate reference system.
    pub x: f64,
    /// Second spatial ordinate in the geometry’s coordinate reference system.
    pub y: f64,
    /// Elevation, present for XYZ and XYZM coordinates.
    pub z: Option<f64>,
    /// Application-defined measure, present for XYM and XYZM coordinates.
    pub m: Option<f64>,
}

impl Coordinate {
    /// Create a two-dimensional coordinate.
    pub const fn xy(x: f64, y: f64) -> Self {
        Self {
            x,
            y,
            z: None,
            m: None,
        }
    }

    /// Bind this position as a binary geometry or geography point.
    ///
    /// The SQL context determines whether the parameter is geometry or geography.
    pub fn encode_point(
        self,
        srid: Option<i32>,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'static>, Error> {
        let bytes = self.point_ewkb(srid);
        out.write(&bytes[..point_len(self.dimensions(), srid)])?;
        Ok(EncodedParameter::written(
            ParamType::Infer,
            FieldFormat::Binary,
        ))
    }

    fn dimensions(self) -> Dimensions {
        Dimensions::new(self.z.is_some(), self.m.is_some())
    }

    fn point_ewkb(self, srid: Option<i32>) -> [u8; 41] {
        let mut bytes = [0; 41];
        bytes[0] = 1;
        let dimensions = self.dimensions();
        let mut code = 1_u32;
        if dimensions.has_z() {
            code |= Z_FLAG;
        }
        if dimensions.has_m() {
            code |= M_FLAG;
        }
        if let Some(srid) = srid {
            code |= SRID_FLAG;
            bytes[5..9].copy_from_slice(&srid.to_le_bytes());
        }
        bytes[1..5].copy_from_slice(&code.to_le_bytes());
        let (slots, _) = bytes[point_header_len(srid)..].as_chunks_mut::<8>();
        for (slot, ordinate) in slots.iter_mut().zip(self.ordinates()) {
            *slot = ordinate.to_le_bytes();
        }
        bytes
    }

    fn ordinates(self) -> impl Iterator<Item = f64> {
        [Some(self.x), Some(self.y), self.z, self.m]
            .into_iter()
            .flatten()
    }
}

fn point_header_len(srid: Option<i32>) -> usize {
    if srid.is_some() { 9 } else { 5 }
}

fn point_len(dimensions: Dimensions, srid: Option<i32>) -> usize {
    point_header_len(srid) + dimensions.coordinate_size()
}

/// Owned EWKB for a PostGIS `geometry` value.
///
/// Bind it in a context that resolves the parameter type to `geometry`. The
/// PostGIS OID is assigned by the database. Decode with [`FromSql`] or create
/// the value from existing EWKB. Equality compares the stored wire bytes.
#[derive(Clone, Debug)]
pub struct Geometry {
    bytes: Vec<u8>,
    metadata: Metadata,
}

/// A PostGIS `geometry` view borrowed from a SQL row or an EWKB buffer.
///
/// Binary EWKB and hexadecimal text both borrow the original input.
/// Coordinates, rings, and nested shapes are decoded when iterated. The
/// decoder allows up to 128 levels of nested shapes. With
/// `serde`, the view streams a tagged spatial object directly to a serializer.
/// The object contains `type`, `srid`, `dimensions`, `empty`, and either
/// `coordinates`, `geometries`, or the NURBS fields `degree`, `control_points`,
/// and `knots`. Nonfinite ordinates use the strings `NaN`,
/// `Infinity` and `-Infinity`. Empty points use an empty coordinate array.
/// Equality compares the original wire representation and inherited SRID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GeometryRef<'row> {
    source: Source<'row>,
    metadata: Metadata,
}

/// Owned EWKB for a PostGIS `geography` value.
///
/// Bind it in a context that resolves the parameter type to `geography`.
/// SQL enforces geography type and coordinate-system constraints on assignment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Geography(Geometry);

/// A PostGIS `geography` view borrowed from a SQL row or an EWKB buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GeographyRef<'row>(GeometryRef<'row>);

impl Geometry {
    /// Validate and take ownership of binary EWKB or WKB.
    pub fn from_ewkb(bytes: Vec<u8>) -> Result<Self, Error> {
        let metadata = GeometryRef::from_ewkb(&bytes)?.metadata;
        Ok(Self { bytes, metadata })
    }

    /// Decode hexadecimal EWKB or WKB into an owned geometry.
    pub fn from_hex_ewkb(hex: &str) -> Result<Self, Error> {
        GeometryRef::from_hex_ewkb(hex)?.try_to_owned()
    }

    /// Construct a point with optional Z and M ordinates.
    pub fn point(coordinate: Coordinate, srid: Option<i32>) -> Self {
        let dimensions = coordinate.dimensions();
        let bytes = coordinate.point_ewkb(srid)[..point_len(dimensions, srid)].to_vec();
        let empty = coordinate.x.is_nan() && coordinate.y.is_nan();
        Self {
            bytes,
            metadata: Metadata {
                geometry_type: GeometryType::Point,
                dimensions,
                srid,
                explicit_srid: srid.is_some(),
                order: ByteOrder::Little,
                body_offset: point_header_len(srid),
                count: usize::from(!empty),
                empty,
            },
        }
    }

    /// View the geometry without copying.
    pub fn as_ref(&self) -> GeometryRef<'_> {
        GeometryRef {
            source: Source::Binary(&self.bytes),
            metadata: self.metadata,
        }
    }

    /// Borrow the binary EWKB.
    pub fn as_ewkb(&self) -> &[u8] {
        &self.bytes
    }

    /// Take the binary EWKB.
    pub fn into_ewkb(self) -> Vec<u8> {
        self.bytes
    }

    /// Check whether this geometry can be encoded as GeoJSON.
    #[cfg(feature = "serde")]
    pub fn as_geojson(&self) -> Result<GeoJson<'_>, Error> {
        self.as_ref().as_geojson()
    }
}

impl PartialEq for Geometry {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Eq for Geometry {}

impl<'row> GeometryRef<'row> {
    /// Validate and borrow binary EWKB or WKB.
    pub fn from_ewkb(bytes: &'row [u8]) -> Result<Self, Error> {
        Self::parse(Source::Binary(bytes), "Geometry")
    }

    /// Validate and borrow hexadecimal EWKB or WKB, optionally prefixed with `\x`.
    pub fn from_hex_ewkb(hex: &'row str) -> Result<Self, Error> {
        Self::parse_hex(hex.as_bytes(), "Geometry")
    }

    /// Borrow the original binary value when available.
    ///
    /// For a nested shape this is its original wire slice, which may inherit
    /// the SRID from its parent. Binding or taking ownership adds that SRID
    /// to the header when needed.
    pub const fn as_ewkb(self) -> Option<&'row [u8]> {
        match self.source {
            Source::Binary(bytes) => Some(bytes),
            Source::Hex(_) => None,
        }
    }

    /// Borrow the hexadecimal value when available, without the optional prefix.
    pub fn as_hex_ewkb(self) -> Option<&'row str> {
        match self.source {
            Source::Hex(bytes) => Some(str::from_utf8(bytes).expect("validated EWKB hex")),
            Source::Binary(_) => None,
        }
    }

    /// Copy the geometry into owned binary EWKB, including any inherited SRID.
    pub fn try_to_owned(self) -> Result<Geometry, Error> {
        let mut bytes = Vec::new();
        let size = self.source.len() + if self.inherits_srid() { 4 } else { 0 };
        bytes.try_reserve_exact(size)?;
        self.write_ewkb(|chunk| {
            bytes.extend_from_slice(chunk);
            Ok::<_, Error>(())
        })?;
        let mut metadata = self.metadata;
        if self.inherits_srid() {
            metadata.explicit_srid = true;
            metadata.body_offset += 4;
        }
        Ok(Geometry { bytes, metadata })
    }

    /// The type of shape.
    pub const fn geometry_type(self) -> GeometryType {
        self.metadata.geometry_type
    }

    /// The ordinates declared by the wire value.
    pub const fn dimensions(self) -> Dimensions {
        self.metadata.dimensions
    }

    /// The spatial reference identifier, including any inherited from the parent.
    pub const fn srid(self) -> Option<i32> {
        self.metadata.srid
    }

    /// Whether the shape contains no positions.
    pub const fn is_empty(self) -> bool {
        self.metadata.empty
    }

    /// The coordinate of a non-empty Point.
    pub fn point(self) -> Option<Coordinate> {
        (self.geometry_type() == GeometryType::Point)
            .then(|| {
                self.coordinates()
                    .and_then(|mut positions| positions.next())
            })
            .flatten()
    }

    /// Iterate the positions of a Point, LineString, or CircularString.
    pub fn coordinates(self) -> Option<Coordinates<'row>> {
        match self.geometry_type().layout() {
            Layout::Point | Layout::Coordinates => Some(Coordinates {
                source: self.body(),
                count: self.metadata.count,
                dimensions: self.dimensions(),
                order: self.metadata.order,
            }),
            _ => None,
        }
    }

    /// Iterate the rings of a Polygon or Triangle.
    pub fn rings(self) -> Option<Rings<'row>> {
        match self.geometry_type().layout() {
            Layout::Rings => Some(Rings {
                source: self.body(),
                count: self.metadata.count,
                dimensions: self.dimensions(),
                order: self.metadata.order,
            }),
            _ => None,
        }
    }

    /// Iterate nested geometries of collections, compound curves, curve
    /// polygons, polyhedral surfaces, and triangulated irregular networks.
    pub fn geometries(self) -> Option<Geometries<'row>> {
        match self.geometry_type().layout() {
            Layout::Geometries => Some(Geometries {
                source: self.body(),
                count: self.metadata.count,
                srid: self.srid(),
            }),
            _ => None,
        }
    }

    /// Check whether this geometry can be encoded as GeoJSON.
    #[cfg(feature = "serde")]
    pub fn as_geojson(self) -> Result<GeoJson<'row>, Error> {
        GeoJson::new(self)
    }

    fn body(self) -> Source<'row> {
        self.source
            .split(self.metadata.body_offset)
            .expect("validated EWKB")
            .1
    }

    fn inherits_srid(self) -> bool {
        !self.metadata.explicit_srid && self.metadata.srid.is_some()
    }

    fn write_ewkb<E>(self, mut write: impl FnMut(&[u8]) -> Result<(), E>) -> Result<(), E> {
        let mut source = self.source;
        if let Some(srid) = self.srid().filter(|_| self.inherits_srid()) {
            let (mut header, body) = source.split(5).expect("validated EWKB header");
            let mut header = header.read::<5>().expect("validated EWKB header");
            let order = self.metadata.order;
            let code = order.u32(header[1..].try_into().expect("EWKB type size")) | SRID_FLAG;
            header[1..].copy_from_slice(&order.u32_bytes(code));
            write(&header[..])?;
            write(&order.u32_bytes(srid as u32))?;
            source = body;
        }
        match source {
            Source::Binary(bytes) => write(bytes),
            Source::Hex(mut bytes) => {
                let mut binary = [0; 128];
                while !bytes.is_empty() {
                    let chunk_len = binary.len().min(bytes.len() / 2);
                    let (hex, remaining) = bytes.split_at(chunk_len * 2);
                    for (byte, pair) in binary.iter_mut().zip(hex.as_chunks::<2>().0) {
                        *byte = hex_byte(pair);
                    }
                    write(&binary[..chunk_len])?;
                    bytes = remaining;
                }
                Ok(())
            }
        }
    }

    fn parse_hex(bytes: &'row [u8], target: &'static str) -> Result<Self, Error> {
        let bytes = bytes.strip_prefix(b"\\x").unwrap_or(bytes);
        if !bytes.len().is_multiple_of(2) || !bytes.iter().all(u8::is_ascii_hexdigit) {
            return Err(Error::DecodeField { target });
        }
        Self::parse(Source::Hex(bytes), target)
    }

    fn parse(source: Source<'row>, target: &'static str) -> Result<Self, Error> {
        let mut remaining = source;
        let metadata = decode(&mut remaining, None, 0)
            .filter(|_| remaining.is_empty())
            .ok_or(Error::DecodeField { target })?;
        Ok(Self { source, metadata })
    }

    fn from_field(field: Field<'row>, target: &'static str) -> Result<Self, Error> {
        let bytes = field.as_bytes().ok_or(Error::NullField)?;
        match field.format() {
            FieldFormat::Binary => Self::parse(Source::Binary(bytes), target),
            FieldFormat::Text => Self::parse_hex(bytes, target),
        }
    }
}

impl Geography {
    /// Validate and take ownership of binary EWKB or WKB.
    pub fn from_ewkb(bytes: Vec<u8>) -> Result<Self, Error> {
        let metadata = GeographyRef::from_ewkb(&bytes)?.0.metadata;
        Ok(Self(Geometry { bytes, metadata }))
    }

    /// Decode hexadecimal EWKB or WKB into an owned geography.
    pub fn from_hex_ewkb(hex: &str) -> Result<Self, Error> {
        GeographyRef::from_hex_ewkb(hex)?.try_to_owned()
    }

    /// Construct a point with X (longitude), Y (latitude), optional Z and M.
    pub fn point(coordinate: Coordinate, srid: Option<i32>) -> Self {
        Self(Geometry::point(coordinate, srid))
    }

    /// View the geography without copying.
    pub fn as_ref(&self) -> GeographyRef<'_> {
        GeographyRef(self.0.as_ref())
    }

    /// Borrow the binary EWKB.
    pub fn as_ewkb(&self) -> &[u8] {
        self.0.as_ewkb()
    }

    /// Take the binary EWKB.
    pub fn into_ewkb(self) -> Vec<u8> {
        self.0.into_ewkb()
    }

    /// Check whether this geography can be encoded as GeoJSON.
    #[cfg(feature = "serde")]
    pub fn as_geojson(&self) -> Result<GeoJson<'_>, Error> {
        self.as_ref().as_geojson()
    }
}

impl<'row> GeographyRef<'row> {
    /// Validate and borrow binary EWKB or WKB.
    pub fn from_ewkb(bytes: &'row [u8]) -> Result<Self, Error> {
        GeometryRef::parse(Source::Binary(bytes), "Geography").map(Self)
    }

    /// Validate and borrow hexadecimal EWKB or WKB.
    pub fn from_hex_ewkb(hex: &'row str) -> Result<Self, Error> {
        GeometryRef::parse_hex(hex.as_bytes(), "Geography").map(Self)
    }

    /// View the shared PostGIS geometry representation.
    pub const fn as_geometry(self) -> GeometryRef<'row> {
        self.0
    }

    /// Borrow the original binary value when available.
    pub const fn as_ewkb(self) -> Option<&'row [u8]> {
        self.0.as_ewkb()
    }

    /// Borrow the hexadecimal value when available, without the optional prefix.
    pub fn as_hex_ewkb(self) -> Option<&'row str> {
        self.0.as_hex_ewkb()
    }

    /// Copy the geography into owned binary EWKB.
    pub fn try_to_owned(self) -> Result<Geography, Error> {
        self.0.try_to_owned().map(Geography)
    }

    /// The type of shape.
    pub const fn geometry_type(self) -> GeometryType {
        self.0.geometry_type()
    }

    /// The ordinates declared by the wire value.
    pub const fn dimensions(self) -> Dimensions {
        self.0.dimensions()
    }

    /// The spatial reference identifier.
    pub const fn srid(self) -> Option<i32> {
        self.0.srid()
    }

    /// Whether the shape contains no positions.
    pub const fn is_empty(self) -> bool {
        self.0.is_empty()
    }

    /// The coordinate of a non-empty Point.
    pub fn point(self) -> Option<Coordinate> {
        self.0.point()
    }

    /// Iterate the positions of a Point, LineString, or CircularString.
    pub fn coordinates(self) -> Option<Coordinates<'row>> {
        self.0.coordinates()
    }

    /// Iterate the rings of a Polygon or Triangle.
    pub fn rings(self) -> Option<Rings<'row>> {
        self.0.rings()
    }

    /// Iterate nested shapes as shared geometry views.
    pub fn geometries(self) -> Option<Geometries<'row>> {
        self.0.geometries()
    }

    /// Check whether this geography can be encoded as GeoJSON.
    #[cfg(feature = "serde")]
    pub fn as_geojson(self) -> Result<GeoJson<'row>, Error> {
        self.0.as_geojson()
    }
}

impl<'row> FromSql<'row> for GeometryRef<'row> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        Self::from_field(field, "Geometry")
    }
}

impl<'row> FromSql<'row> for GeographyRef<'row> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        GeometryRef::from_field(field, "Geography").map(Self)
    }
}

impl FromSql<'_> for Geometry {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        GeometryRef::from_sql(field)?.try_to_owned()
    }
}

impl FromSql<'_> for Geography {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        GeographyRef::from_sql(field)?.try_to_owned()
    }
}

impl<'row> TryFrom<Field<'row>> for GeometryRef<'row> {
    type Error = Error;

    fn try_from(field: Field<'row>) -> Result<Self, Self::Error> {
        Self::from_sql(field)
    }
}

impl<'row> TryFrom<Field<'row>> for GeographyRef<'row> {
    type Error = Error;

    fn try_from(field: Field<'row>) -> Result<Self, Self::Error> {
        Self::from_sql(field)
    }
}

impl TryFrom<Field<'_>> for Geometry {
    type Error = Error;

    fn try_from(field: Field<'_>) -> Result<Self, Self::Error> {
        Self::from_sql(field)
    }
}

impl TryFrom<Field<'_>> for Geography {
    type Error = Error;

    fn try_from(field: Field<'_>) -> Result<Self, Self::Error> {
        Self::from_sql(field)
    }
}

impl ToSql for GeometryRef<'_> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        if let Some(bytes) = self.as_ewkb().filter(|_| !self.inherits_srid()) {
            return Ok(EncodedParameter::binary(ParamType::Infer, Some(bytes)));
        }
        self.write_ewkb(|part| out.write(part))?;
        Ok(EncodedParameter::written(
            ParamType::Infer,
            FieldFormat::Binary,
        ))
    }
}

impl ToSql for GeographyRef<'_> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        self.0.encode(out)
    }
}

impl ToSql for Geometry {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::binary(
            ParamType::Infer,
            Some(&self.bytes),
        ))
    }
}

impl ToSql for Geography {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        self.0.encode(out)
    }
}

impl fmt::Display for GeometryRef<'_> {
    /// Write hexadecimal EWKB, including any inherited SRID.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_ewkb(|bytes| bytes.iter().try_for_each(|byte| write!(f, "{byte:02X}")))
    }
}

impl fmt::Display for Geometry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_ref().fmt(f)
    }
}

impl fmt::Display for GeographyRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for Geography {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, Copy, Debug)]
enum Layout {
    Point,
    Coordinates,
    Rings,
    Geometries,
    NurbsCurve,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Metadata {
    geometry_type: GeometryType,
    dimensions: Dimensions,
    srid: Option<i32>,
    explicit_srid: bool,
    order: ByteOrder,
    body_offset: usize,
    count: usize,
    empty: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Source<'a> {
    Binary(&'a [u8]),
    Hex(&'a [u8]),
}

impl<'a> Source<'a> {
    fn len(self) -> usize {
        match self {
            Self::Binary(bytes) => bytes.len(),
            Self::Hex(bytes) => bytes.len() / 2,
        }
    }

    fn is_empty(self) -> bool {
        self.len() == 0
    }

    fn split(self, size: usize) -> Option<(Self, Self)> {
        match self {
            Self::Binary(bytes) => bytes
                .split_at_checked(size)
                .map(|(head, tail)| (Self::Binary(head), Self::Binary(tail))),
            Self::Hex(bytes) => bytes
                .split_at_checked(size.checked_mul(2)?)
                .map(|(head, tail)| (Self::Hex(head), Self::Hex(tail))),
        }
    }

    fn take(&mut self, size: usize) -> Option<Self> {
        let (head, tail) = self.split(size)?;
        *self = tail;
        Some(head)
    }

    fn read<const N: usize>(&mut self) -> Option<[u8; N]> {
        match self.take(N)? {
            Self::Binary(bytes) => bytes.try_into().ok(),
            Self::Hex(hex) => {
                let mut bytes = [0; N];
                for (byte, pair) in bytes.iter_mut().zip(hex.as_chunks::<2>().0) {
                    *byte = hex_byte(pair);
                }
                Some(bytes)
            }
        }
    }
}

fn hex_byte(pair: &[u8; 2]) -> u8 {
    fn hex_digit(digit: u8) -> u8 {
        if digit <= b'9' {
            digit - b'0'
        } else {
            (digit | 0x20) - b'a' + 10
        }
    }

    (hex_digit(pair[0]) << 4) | hex_digit(pair[1])
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ByteOrder {
    Big,
    Little,
}

impl ByteOrder {
    fn read(source: &mut Source<'_>) -> Option<Self> {
        match source.read::<1>()? {
            [0] => Some(Self::Big),
            [1] => Some(Self::Little),
            _ => None,
        }
    }

    fn u32(self, bytes: [u8; 4]) -> u32 {
        match self {
            Self::Big => u32::from_be_bytes(bytes),
            Self::Little => u32::from_le_bytes(bytes),
        }
    }

    fn u32_bytes(self, value: u32) -> [u8; 4] {
        match self {
            Self::Big => value.to_be_bytes(),
            Self::Little => value.to_le_bytes(),
        }
    }

    fn f64(self, bytes: [u8; 8]) -> f64 {
        match self {
            Self::Big => f64::from_be_bytes(bytes),
            Self::Little => f64::from_le_bytes(bytes),
        }
    }

    fn read_count(self, source: &mut Source<'_>) -> Option<usize> {
        usize::try_from(self.u32(source.read()?)).ok()
    }
}

fn decode(source: &mut Source<'_>, parent_srid: Option<i32>, depth: usize) -> Option<Metadata> {
    if depth == MAX_DEPTH {
        return None;
    }
    let start = source.len();
    let order = ByteOrder::read(source)?;
    let flags = order.u32(source.read()?);
    let code = flags & !(Z_FLAG | M_FLAG | SRID_FLAG);
    let geometry_type = GeometryType::from_code(code % 1000)?;
    let iso = code / 1000;
    if iso > 3 {
        return None;
    }
    let dimensions = Dimensions::new(
        flags & Z_FLAG != 0 || iso & 1 != 0,
        flags & M_FLAG != 0 || iso & 2 != 0,
    );
    let explicit_srid = flags & SRID_FLAG != 0;
    let srid = if explicit_srid {
        Some(order.u32(source.read()?) as i32)
    } else {
        parent_srid
    };

    let layout = geometry_type.layout();
    let mut count = match layout {
        Layout::Point | Layout::NurbsCurve => 1,
        _ => order.read_count(source)?,
    };
    let body_offset = start - source.len();
    let mut empty = count == 0;
    match layout {
        Layout::Point => {
            let mut point = source.take(dimensions.coordinate_size())?;
            let x = order.f64(point.read()?);
            let y = order.f64(point.read()?);
            empty = x.is_nan() && y.is_nan();
            count = usize::from(!empty);
        }
        Layout::Coordinates => {
            source.take(count.checked_mul(dimensions.coordinate_size())?)?;
        }
        Layout::Rings => {
            if geometry_type == GeometryType::Triangle && count > 1 {
                return None;
            }
            empty = true;
            for _ in 0..count {
                let ring = order.read_count(source)?;
                source.take(ring.checked_mul(dimensions.coordinate_size())?)?;
                empty &= ring == 0;
            }
        }
        Layout::NurbsCurve => {
            let curve = nurbs::decode(source, dimensions, order)?;
            empty = curve.points.len() == 0;
        }
        Layout::Geometries => {
            empty = true;
            for _ in 0..count {
                let child = decode(source, srid, depth + 1)?;
                if !geometry_type.accepts_child(child.geometry_type)
                    || (geometry_type != GeometryType::GeometryCollection
                        && dimensions != child.dimensions)
                {
                    return None;
                }
                empty &= child.empty;
            }
        }
    }
    Some(Metadata {
        geometry_type,
        dimensions,
        srid,
        explicit_srid,
        order,
        body_offset,
        count,
        empty,
    })
}

/// An exact-size iterator over coordinates borrowed from EWKB.
#[derive(Clone, Debug)]
pub struct Coordinates<'row> {
    source: Source<'row>,
    count: usize,
    dimensions: Dimensions,
    order: ByteOrder,
}

impl Iterator for Coordinates<'_> {
    type Item = Coordinate;

    fn next(&mut self) -> Option<Self::Item> {
        if self.count == 0 {
            return None;
        }
        self.count -= 1;
        Some(
            self.dimensions
                .read_coordinate(self.order, &mut self.source)
                .expect("validated EWKB coordinate"),
        )
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.count, Some(self.count))
    }
}

impl ExactSizeIterator for Coordinates<'_> {}
impl FusedIterator for Coordinates<'_> {}

/// An exact-size iterator over Polygon or Triangle rings borrowed from EWKB.
#[derive(Clone, Debug)]
pub struct Rings<'row> {
    source: Source<'row>,
    count: usize,
    dimensions: Dimensions,
    order: ByteOrder,
}

impl<'row> Iterator for Rings<'row> {
    type Item = Coordinates<'row>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.count == 0 {
            return None;
        }
        self.count -= 1;
        let count = self
            .order
            .read_count(&mut self.source)
            .expect("validated EWKB ring");
        let source = self
            .source
            .take(count * self.dimensions.coordinate_size())
            .expect("validated EWKB ring");
        Some(Coordinates {
            source,
            count,
            dimensions: self.dimensions,
            order: self.order,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.count, Some(self.count))
    }
}

impl ExactSizeIterator for Rings<'_> {}
impl FusedIterator for Rings<'_> {}

/// An exact-size iterator over nested shapes borrowed from EWKB.
#[derive(Clone, Debug)]
pub struct Geometries<'row> {
    source: Source<'row>,
    count: usize,
    srid: Option<i32>,
}

impl<'row> Iterator for Geometries<'row> {
    type Item = GeometryRef<'row>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.count == 0 {
            return None;
        }
        self.count -= 1;
        let start = self.source;
        let metadata = decode(&mut self.source, self.srid, 0).expect("validated EWKB geometry");
        let (source, _) = start
            .split(start.len() - self.source.len())
            .expect("validated EWKB geometry");
        Some(GeometryRef { source, metadata })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.count, Some(self.count))
    }
}

impl ExactSizeIterator for Geometries<'_> {}
impl FusedIterator for Geometries<'_> {}

#[cfg(test)]
mod tests;
