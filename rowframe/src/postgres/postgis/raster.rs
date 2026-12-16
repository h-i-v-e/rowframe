use std::borrow::Cow;

use crate::postgres::{EncodedParameter, ParamType, ParameterBuffer, PostgresFormat, ToSql};
use crate::{Error, Field, FieldFormat, FromSql};

mod record;
#[cfg(feature = "serde")]
mod serialization;
#[cfg(test)]
mod tests;

pub use record::{AddBandArg, GeomVal, RastBandArg, ReclassArg, SummaryStats, UnionArg};

const HEADER_LEN: usize = 61;
const OFFLINE: u8 = 0x80;
const HAS_NODATA: u8 = 0x40;
const IS_NODATA: u8 = 0x20;
const PIXEL_TYPE_MASK: u8 = 0x0f;
const HEX: &[u8; 16] = b"0123456789ABCDEF";
const INVALID_RASTER: Error = Error::DecodeField { target: "Raster" };

/// An owned PostGIS raster in raster WKB format.
///
/// Select native `raster` columns in text format, or use `ST_AsBinary(rast)`
/// to read WKB using PostgreSQL's `bytea` type. Parameters bind as HexWKB text.
/// Resolve the parameter's database-specific OID with a cast such as
/// `$1::raster`.
#[derive(Clone, Debug)]
pub struct Raster {
    wkb: Vec<u8>,
    header: Header,
}

impl Raster {
    /// Validate and take ownership of raster WKB bytes.
    pub fn from_wkb(wkb: Vec<u8>) -> Result<Self, Error> {
        let header = RasterRef::from_wkb(&wkb)?.header;
        Ok(Self { wkb, header })
    }

    /// Decode native PostGIS raster output or PostgreSQL hex `bytea` text.
    pub fn from_hex_wkb(hex: &str) -> Result<Self, Error> {
        RasterRef::from_hex_wkb(hex)?.try_to_owned()
    }

    /// Borrow the raster and inspect its metadata and bands.
    pub fn as_ref(&self) -> RasterRef<'_> {
        RasterRef {
            wire: Wire::Binary(&self.wkb),
            header: self.header,
        }
    }

    /// Borrow the raster WKB bytes.
    pub fn as_wkb(&self) -> &[u8] {
        &self.wkb
    }

    /// Take ownership of the raster WKB bytes.
    pub fn into_wkb(self) -> Vec<u8> {
        self.wkb
    }

    /// Return the raster's dimensions and spatial reference metadata.
    pub fn metadata(&self) -> RasterMetadata {
        self.header.metadata
    }

    /// Iterate over all the raster's bands in storage order.
    pub fn bands(&self) -> impl ExactSizeIterator<Item = RasterBandRef<'_>> {
        self.as_ref().bands()
    }

    /// Find a band using a zero-based index.
    pub fn band(&self, index: usize) -> Option<RasterBandRef<'_>> {
        self.as_ref().band(index)
    }
}

impl PartialEq for Raster {
    fn eq(&self, other: &Self) -> bool {
        self.wkb == other.wkb
    }
}

impl Eq for Raster {}

/// A PostGIS raster borrowed from native HexWKB text or binary raster WKB.
///
/// Pixel data stays in the original buffer. Viewing metadata, iterating over
/// bands, and reading individual pixels do not allocate.
///
/// With `serde`, serialization emits metadata and band objects. Inline bands
/// emit row-major pixels, while external bands emit a band index and path bytes.
/// Non-finite values serialize as `"NaN"`, `"Infinity"`, or `"-Infinity"`.
#[derive(Clone, Copy, Debug)]
pub struct RasterRef<'row> {
    wire: Wire<'row>,
    header: Header,
}

impl<'row> RasterRef<'row> {
    /// Validate and borrow raster WKB bytes, as returned by `ST_AsBinary`.
    pub fn from_wkb(wkb: &'row [u8]) -> Result<Self, Error> {
        Self::parse(Wire::Binary(wkb))
    }

    /// Validate and borrow HexWKB, allowing a PostgreSQL `bytea` hex prefix.
    pub fn from_hex_wkb(hex: &'row str) -> Result<Self, Error> {
        let hex = hex.strip_prefix("\\x").unwrap_or(hex);
        if !hex.len().is_multiple_of(2) || !hex.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return Err(INVALID_RASTER);
        }
        Self::parse(Wire::Hex(hex))
    }

    fn parse(wire: Wire<'row>) -> Result<Self, Error> {
        let (header, mut remaining) = wire.split_at(HEADER_LEN).ok_or(INVALID_RASTER)?;
        let header = Header::parse(header.array::<HEADER_LEN>(0))?;
        for _ in 0..header.metadata.band_count {
            (_, remaining) = parse_band(remaining, header)?;
        }
        if remaining.len() != 0 {
            return Err(INVALID_RASTER);
        }
        Ok(Self { wire, header })
    }

    /// Return the raster WKB bytes when the input was binary.
    pub fn as_wkb(self) -> Option<&'row [u8]> {
        match self.wire {
            Wire::Binary(wkb) => Some(wkb),
            Wire::Hex(_) => None,
        }
    }

    /// Return the raster HexWKB text when the input was text.
    pub fn as_hex_wkb(self) -> Option<&'row str> {
        match self.wire {
            Wire::Binary(_) => None,
            Wire::Hex(hex) => Some(hex),
        }
    }

    /// Copy or decode the raster into owned WKB storage.
    pub fn try_to_owned(self) -> Result<Raster, Error> {
        Ok(Raster {
            wkb: self.wire.try_to_vec()?,
            header: self.header,
        })
    }

    /// Return the raster's dimensions and spatial reference metadata.
    pub fn metadata(self) -> RasterMetadata {
        self.header.metadata
    }

    /// Iterate over all the raster's bands in storage order.
    pub fn bands(self) -> impl ExactSizeIterator<Item = RasterBandRef<'row>> {
        let (_, mut remaining) = self.wire.split_at(HEADER_LEN).expect("validated header");
        (0..self.header.metadata.band_count).map(move |_| {
            let band;
            (band, remaining) = parse_band(remaining, self.header).expect("validated band");
            band
        })
    }

    /// Find a band using a zero-based index.
    pub fn band(self, index: usize) -> Option<RasterBandRef<'row>> {
        self.bands().nth(index)
    }
}

impl PartialEq for RasterRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self.wire, other.wire) {
            (Wire::Binary(left), Wire::Binary(right)) => left == right,
            (Wire::Hex(left), Wire::Hex(right)) => left.eq_ignore_ascii_case(right),
            (left, right) => {
                left.len() == right.len()
                    && (0..left.len()).all(|offset| left.byte(offset) == right.byte(offset))
            }
        }
    }
}

impl Eq for RasterRef<'_> {}

impl<'row> FromSql<'row> for RasterRef<'row> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        let bytes = field.as_bytes().ok_or(Error::NullField)?;
        match field.format() {
            FieldFormat::Binary => Self::from_wkb(bytes),
            FieldFormat::Text => {
                Self::from_hex_wkb(std::str::from_utf8(bytes).map_err(|_| INVALID_RASTER)?)
            }
        }
    }
}

impl FromSql<'_> for Raster {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        RasterRef::from_sql(field)?.try_to_owned()
    }
}

impl<'row> TryFrom<Field<'row>> for RasterRef<'row> {
    type Error = Error;

    fn try_from(field: Field<'row>) -> Result<Self, Error> {
        Self::from_sql(field)
    }
}

impl TryFrom<Field<'_>> for Raster {
    type Error = Error;

    fn try_from(field: Field<'_>) -> Result<Self, Error> {
        Self::from_sql(field)
    }
}

impl ToSql for RasterRef<'_> {
    fn encode<'value>(
        &'value self,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'value>, Error> {
        match self.wire {
            Wire::Hex(hex) => Ok(EncodedParameter::text(ParamType::Infer, Some(hex))),
            Wire::Binary(wkb) => encode_wkb(wkb, out),
        }
    }

    fn null_format() -> PostgresFormat {
        PostgresFormat::Text
    }
}

impl ToSql for Raster {
    fn encode<'value>(
        &'value self,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'value>, Error> {
        encode_wkb(self.as_wkb(), out)
    }

    fn null_format() -> PostgresFormat {
        PostgresFormat::Text
    }
}

fn encode_wkb<'value>(
    bytes: &[u8],
    out: &mut ParameterBuffer<'_>,
) -> Result<EncodedParameter<'value>, Error> {
    write_wkb_hex(bytes, out)?;
    Ok(EncodedParameter::written(
        ParamType::Infer,
        FieldFormat::Text,
    ))
}

fn write_wkb_hex(bytes: &[u8], out: &mut ParameterBuffer<'_>) -> Result<(), Error> {
    let mut hex = [0; 128];
    for chunk in bytes.chunks(hex.len() / 2) {
        for (&byte, pair) in chunk.iter().zip(hex.as_chunks_mut::<2>().0) {
            pair[0] = HEX[usize::from(byte >> 4)];
            pair[1] = HEX[usize::from(byte & 0x0f)];
        }
        out.write(&hex[..chunk.len() * 2])?;
    }
    Ok(())
}

/// Raster dimensions, band count, and affine georeferencing coefficients.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RasterMetadata {
    /// Number of pixel columns.
    pub width: u16,
    /// Number of pixel rows.
    pub height: u16,
    /// Number of bands.
    pub band_count: u16,
    /// Spatial reference system identifier.
    pub srid: i32,
    /// Horizontal scale per pixel column.
    pub scale_x: f64,
    /// Vertical scale per pixel row.
    pub scale_y: f64,
    /// X coordinate of the upper-left raster corner.
    pub upper_left_x: f64,
    /// Y coordinate of the upper-left raster corner.
    pub upper_left_y: f64,
    /// Horizontal skew per pixel row.
    pub skew_x: f64,
    /// Vertical skew per pixel column.
    pub skew_y: f64,
}

impl RasterMetadata {
    /// Transform zero-based raster coordinates to the raster's CRS.
    ///
    /// Integer coordinates identify pixel corners. Add 0.5 to each axis
    /// to transform a pixel center.
    pub fn pixel_to_world(self, x: f64, y: f64) -> (f64, f64) {
        (
            self.upper_left_x + self.scale_x * x + self.skew_x * y,
            self.upper_left_y + self.skew_y * x + self.scale_y * y,
        )
    }
}

/// PostGIS raster band pixel types.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RasterPixelType {
    /// One-bit Boolean (one byte per WKB pixel).
    Bit1,
    /// Two-bit unsigned integer (one byte per WKB pixel).
    UInt2,
    /// Four-bit unsigned integer (one byte per WKB pixel).
    UInt4,
    /// Eight-bit signed integer.
    Int8,
    /// Eight-bit unsigned integer.
    UInt8,
    /// Sixteen-bit signed integer.
    Int16,
    /// Sixteen-bit unsigned integer.
    UInt16,
    /// Thirty-two-bit signed integer.
    Int32,
    /// Thirty-two-bit unsigned integer.
    UInt32,
    /// Sixteen-bit IEEE floating-point value.
    Float16,
    /// Thirty-two-bit IEEE floating-point value.
    Float32,
    /// Sixty-four-bit IEEE floating-point value.
    Float64,
}

impl RasterPixelType {
    /// Return the pixel-type name accepted by PostGIS raster functions.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bit1 => "1BB",
            Self::UInt2 => "2BUI",
            Self::UInt4 => "4BUI",
            Self::Int8 => "8BSI",
            Self::UInt8 => "8BUI",
            Self::Int16 => "16BSI",
            Self::UInt16 => "16BUI",
            Self::Int32 => "32BSI",
            Self::UInt32 => "32BUI",
            Self::Float16 => "16BF",
            Self::Float32 => "32BF",
            Self::Float64 => "64BF",
        }
    }

    /// Number of bytes per pixel in raster WKB.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bit1 | Self::UInt2 | Self::UInt4 | Self::Int8 | Self::UInt8 => 1,
            Self::Int16 | Self::UInt16 | Self::Float16 => 2,
            Self::Int32 | Self::UInt32 | Self::Float32 => 4,
            Self::Float64 => 8,
        }
    }

    fn parse(flags: u8) -> Result<Self, Error> {
        match flags & PIXEL_TYPE_MASK {
            0 => Ok(Self::Bit1),
            1 => Ok(Self::UInt2),
            2 => Ok(Self::UInt4),
            3 => Ok(Self::Int8),
            4 => Ok(Self::UInt8),
            5 => Ok(Self::Int16),
            6 => Ok(Self::UInt16),
            7 => Ok(Self::Int32),
            8 => Ok(Self::UInt32),
            9 => Ok(Self::Float16),
            10 => Ok(Self::Float32),
            11 => Ok(Self::Float64),
            _ => Err(INVALID_RASTER),
        }
    }

    fn read(self, wire: Wire<'_>, offset: usize, order: ByteOrder) -> f64 {
        match self {
            Self::Bit1 => f64::from(wire.byte(offset) & 0x01),
            Self::UInt2 => f64::from(wire.byte(offset) & 0x03),
            Self::UInt4 => f64::from(wire.byte(offset) & 0x0f),
            Self::Int8 => f64::from(i8::from_ne_bytes(wire.array(offset))),
            Self::UInt8 => f64::from(wire.byte(offset)),
            Self::Int16 => f64::from(i16::from_le_bytes(order.little(wire.array(offset)))),
            Self::UInt16 => f64::from(u16::from_le_bytes(order.little(wire.array(offset)))),
            Self::Int32 => f64::from(i32::from_le_bytes(order.little(wire.array(offset)))),
            Self::UInt32 => f64::from(u32::from_le_bytes(order.little(wire.array(offset)))),
            Self::Float16 => decode_float16(u16::from_le_bytes(order.little(wire.array(offset)))),
            Self::Float32 => f64::from(f32::from_le_bytes(order.little(wire.array(offset)))),
            Self::Float64 => f64::from_le_bytes(order.little(wire.array(offset))),
        }
    }
}

fn decode_float16(bits: u16) -> f64 {
    let sign = u64::from(bits & 0x8000) << 48;
    let fraction = bits & 0x03ff;
    let exponent = (bits >> 10) & 0x1f;
    match exponent {
        0 => f64::from_bits(sign | (f64::from(fraction) * (1.0 / 16_777_216.0)).to_bits()),
        31 => f64::from_bits(sign | 0x7ff0_0000_0000_0000 | (u64::from(fraction) << 42)),
        _ => f64::from_bits(
            sign | ((u64::from(exponent) + 1008) << 52) | (u64::from(fraction) << 42),
        ),
    }
}

/// A borrowed band of a raster.
#[derive(Clone, Copy, Debug)]
pub struct RasterBandRef<'row> {
    data: BandData<'row>,
    pixel_type: RasterPixelType,
    nodata: Option<f64>,
    is_nodata: bool,
    order: ByteOrder,
    width: u16,
    height: u16,
}

impl<'row> RasterBandRef<'row> {
    /// Width of the band in pixels.
    pub const fn width(self) -> u16 {
        self.width
    }

    /// Height of the band in pixels.
    pub const fn height(self) -> u16 {
        self.height
    }

    /// Type of the band's pixels.
    pub const fn pixel_type(self) -> RasterPixelType {
        self.pixel_type
    }

    /// The configured nodata value.
    pub const fn nodata(self) -> Option<f64> {
        self.nodata
    }

    /// Whether PostGIS has marked the whole band as nodata.
    pub const fn is_nodata(self) -> bool {
        self.is_nodata
    }

    /// The external dataset reference for an out-of-database band.
    pub const fn external(self) -> Option<ExternalRasterBandRef<'row>> {
        match self.data {
            BandData::Inline(_) => None,
            BandData::External(external) => Some(external),
        }
    }

    /// Return the stored pixel at zero-based column `x` and row `y`.
    ///
    /// The result includes nodata values. External bands and coordinates
    /// outside the raster return `None`.
    pub fn pixel(self, x: u16, y: u16) -> Option<f64> {
        let BandData::Inline(data) = self.data else {
            return None;
        };
        if x >= self.width || y >= self.height {
            return None;
        }
        let index = usize::from(y) * usize::from(self.width) + usize::from(x);
        Some(self.pixel_at(data, index))
    }

    /// Return a stored pixel, treating the band's nodata value as missing.
    pub fn value(self, x: u16, y: u16) -> Option<f64> {
        if self.is_nodata {
            return None;
        }
        self.pixel(x, y).filter(|&pixel| {
            !self
                .nodata
                .is_some_and(|nodata| nodata == pixel || (nodata.is_nan() && pixel.is_nan()))
        })
    }

    /// Iterate over all stored pixels in row-major order, including nodata.
    ///
    /// External bands return `None`.
    pub fn pixels(self) -> Option<impl ExactSizeIterator<Item = f64> + 'row> {
        let BandData::Inline(data) = self.data else {
            return None;
        };
        let len = data.len() / self.pixel_type.bytes_per_pixel();
        Some((0..len).map(move |index| self.pixel_at(data, index)))
    }

    fn pixel_at(self, data: Wire<'_>, index: usize) -> f64 {
        self.pixel_type
            .read(data, index * self.pixel_type.bytes_per_pixel(), self.order)
    }
}

/// An out-of-database raster band reference carried by raster WKB.
#[derive(Clone, Copy, Debug)]
pub struct ExternalRasterBandRef<'row> {
    index: u8,
    path: Wire<'row>,
}

impl<'row> ExternalRasterBandRef<'row> {
    /// Zero-based band index in the referenced external raster.
    pub const fn index(self) -> u8 {
        self.index
    }

    /// Path bytes, borrowed from binary WKB or decoded from HexWKB.
    pub fn path(self) -> Result<Cow<'row, [u8]>, Error> {
        match self.path {
            Wire::Binary(bytes) => Ok(Cow::Borrowed(bytes)),
            Wire::Hex(_) => self.path.try_to_vec().map(Cow::Owned),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum BandData<'row> {
    Inline(Wire<'row>),
    External(ExternalRasterBandRef<'row>),
}

fn parse_band(wire: Wire<'_>, header: Header) -> Result<(RasterBandRef<'_>, Wire<'_>), Error> {
    let (flags, remaining) = wire.split_at(1).ok_or(INVALID_RASTER)?;
    let flags = flags.byte(0);
    let pixel_type = RasterPixelType::parse(flags)?;
    let stride = pixel_type.bytes_per_pixel();
    let (nodata, remaining) = remaining.split_at(stride).ok_or(INVALID_RASTER)?;
    let nodata = (flags & HAS_NODATA != 0).then(|| pixel_type.read(nodata, 0, header.order));
    let RasterMetadata { width, height, .. } = header.metadata;
    let (data, remaining) = if flags & OFFLINE != 0 {
        let (index, path) = remaining.split_at(1).ok_or(INVALID_RASTER)?;
        let end = (0..path.len())
            .position(|offset| path.byte(offset) == 0)
            .ok_or(INVALID_RASTER)?;
        let (path, rest) = path.split_at(end).ok_or(INVALID_RASTER)?;
        let (_, remaining) = rest.split_at(1).ok_or(INVALID_RASTER)?;
        let external = ExternalRasterBandRef {
            index: index.byte(0),
            path,
        };
        (BandData::External(external), remaining)
    } else {
        let len = (usize::from(width) * usize::from(height))
            .checked_mul(stride)
            .ok_or(INVALID_RASTER)?;
        let (pixels, remaining) = remaining.split_at(len).ok_or(INVALID_RASTER)?;
        (BandData::Inline(pixels), remaining)
    };
    Ok((
        RasterBandRef {
            data,
            pixel_type,
            nodata,
            is_nodata: nodata.is_some() && flags & IS_NODATA != 0,
            order: header.order,
            width,
            height,
        },
        remaining,
    ))
}

#[derive(Clone, Copy, Debug)]
struct Header {
    order: ByteOrder,
    metadata: RasterMetadata,
}

impl Header {
    fn parse(bytes: [u8; HEADER_LEN]) -> Result<Self, Error> {
        let order = match bytes[0] {
            0 => ByteOrder::Big,
            1 => ByteOrder::Little,
            _ => return Err(INVALID_RASTER),
        };
        let read_u16 = |offset| u16::from_le_bytes(order.little(fixed(&bytes, offset)));
        if read_u16(1) != 0 {
            return Err(INVALID_RASTER);
        }
        let read_f64 = |offset| f64::from_le_bytes(order.little(fixed(&bytes, offset)));
        Ok(Self {
            order,
            metadata: RasterMetadata {
                band_count: read_u16(3),
                scale_x: read_f64(5),
                scale_y: read_f64(13),
                upper_left_x: read_f64(21),
                upper_left_y: read_f64(29),
                skew_x: read_f64(37),
                skew_y: read_f64(45),
                srid: i32::from_le_bytes(order.little(fixed(&bytes, 53))),
                width: read_u16(57),
                height: read_u16(59),
            },
        })
    }
}

fn fixed<const N: usize>(bytes: &[u8], offset: usize) -> [u8; N] {
    bytes[offset..offset + N].try_into().expect("fixed length")
}

#[derive(Clone, Copy, Debug)]
enum ByteOrder {
    Big,
    Little,
}

impl ByteOrder {
    fn little<const N: usize>(self, mut bytes: [u8; N]) -> [u8; N] {
        if let Self::Big = self {
            bytes.reverse();
        }
        bytes
    }
}

#[derive(Clone, Copy, Debug)]
enum Wire<'row> {
    Binary(&'row [u8]),
    Hex(&'row str),
}

impl<'row> Wire<'row> {
    fn len(self) -> usize {
        match self {
            Self::Binary(bytes) => bytes.len(),
            Self::Hex(hex) => hex.len() / 2,
        }
    }

    fn split_at(self, at: usize) -> Option<(Self, Self)> {
        match self {
            Self::Binary(bytes) => {
                let (left, right) = bytes.split_at_checked(at)?;
                Some((Self::Binary(left), Self::Binary(right)))
            }
            Self::Hex(hex) => {
                let (left, right) = hex.split_at_checked(at.checked_mul(2)?)?;
                Some((Self::Hex(left), Self::Hex(right)))
            }
        }
    }

    fn byte(self, offset: usize) -> u8 {
        match self {
            Self::Binary(bytes) => bytes[offset],
            Self::Hex(hex) => {
                let [high, low] = fixed(hex.as_bytes(), offset * 2);
                (hex_digit(high) << 4) | hex_digit(low)
            }
        }
    }

    fn array<const N: usize>(self, offset: usize) -> [u8; N] {
        match self {
            Self::Binary(bytes) => fixed(bytes, offset),
            Self::Hex(_) => std::array::from_fn(|i| self.byte(offset + i)),
        }
    }

    fn try_to_vec(self) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(self.len())?;
        match self {
            Self::Binary(source) => bytes.extend_from_slice(source),
            Self::Hex(_) => bytes.extend((0..self.len()).map(|offset| self.byte(offset))),
        }
        Ok(bytes)
    }
}

fn hex_digit(byte: u8) -> u8 {
    if byte.is_ascii_digit() {
        byte - b'0'
    } else {
        (byte | 0x20) - b'a' + 10
    }
}
