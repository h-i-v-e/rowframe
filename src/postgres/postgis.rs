use super::{EncodedParameter, ParamType, ParameterBuffer, ToSql};
use crate::{Error, Field, FieldFormat, FromSql};

const WGS84_SRID: u32 = 4326;
const POINT_WITH_SRID: u32 = 0x2000_0001;
const POINT_LEN: usize = 25;
const INVALID_WIRE: Error = Error::DecodeField {
    target: "GeographyPoint",
};

/// A two-dimensional PostGIS `geography(Point,4326)` in WGS 84.
///
/// Binds as binary EWKB. Use a parameter whose SQL type resolves to `geography`,
/// since the PostGIS type's OID varies by database. Decodes either binary EWKB
/// or its hexadecimal text form. With `serde`, serializes the `lat` and `lng` fields.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeographyPoint {
    /// Latitude in degrees (the Y coordinate).
    pub lat: f64,
    /// Longitude in degrees (the X coordinate).
    pub lng: f64,
}

impl GeographyPoint {
    /// Create a point from latitude and longitude in degrees.
    pub const fn new(lat: f64, lng: f64) -> Self {
        Self { lat, lng }
    }

    fn to_ewkb(self) -> [u8; POINT_LEN] {
        let mut ewkb = [0; POINT_LEN];
        ewkb[0] = 1;
        ewkb[1..5].copy_from_slice(&POINT_WITH_SRID.to_le_bytes());
        ewkb[5..9].copy_from_slice(&WGS84_SRID.to_le_bytes());
        ewkb[9..17].copy_from_slice(&self.lng.to_le_bytes());
        ewkb[17..].copy_from_slice(&self.lat.to_le_bytes());
        ewkb
    }

    fn from_ewkb(ewkb: &[u8]) -> Result<Self, Error> {
        let (&order, rest) = ewkb.split_first().ok_or(INVALID_WIRE)?;
        let (kind, rest) = rest.split_first_chunk().ok_or(INVALID_WIRE)?;
        let (srid, rest) = rest.split_first_chunk().ok_or(INVALID_WIRE)?;
        let (lng, lat) = rest.split_first_chunk().ok_or(INVALID_WIRE)?;
        let lat = lat.try_into().map_err(|_| INVALID_WIRE)?;

        match order {
            0 if *kind == POINT_WITH_SRID.to_be_bytes() && *srid == WGS84_SRID.to_be_bytes() => {
                Ok(Self::new(f64::from_be_bytes(lat), f64::from_be_bytes(*lng)))
            }
            1 if *kind == POINT_WITH_SRID.to_le_bytes() && *srid == WGS84_SRID.to_le_bytes() => {
                Ok(Self::new(f64::from_le_bytes(lat), f64::from_le_bytes(*lng)))
            }
            _ => Err(INVALID_WIRE),
        }
    }
}

impl ToSql for GeographyPoint {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        out.write(&self.to_ewkb())?;
        Ok(EncodedParameter::written(
            ParamType::Infer,
            FieldFormat::Binary,
        ))
    }
}

impl FromSql<'_> for GeographyPoint {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let bytes = field.as_bytes().ok_or(Error::NullField)?;
        match field.format() {
            FieldFormat::Binary => Self::from_ewkb(bytes),
            FieldFormat::Text => Self::from_ewkb(&decode_hex_ewkb(bytes)?),
        }
    }
}

impl TryFrom<Field<'_>> for GeographyPoint {
    type Error = Error;

    fn try_from(field: Field<'_>) -> Result<Self, Self::Error> {
        Self::from_sql(field)
    }
}

fn decode_hex_ewkb(bytes: &[u8]) -> Result<[u8; POINT_LEN], Error> {
    let bytes = bytes.strip_prefix(b"\\x").unwrap_or(bytes);
    if bytes.len() != 2 * POINT_LEN {
        return Err(INVALID_WIRE);
    }

    let mut ewkb = [0; POINT_LEN];
    for (byte, pair) in ewkb.iter_mut().zip(bytes.chunks_exact(2)) {
        let digit = |byte| char::from(byte).to_digit(16).ok_or(INVALID_WIRE);
        *byte = ((digit(pair[0])? << 4) | digit(pair[1])?) as u8;
    }
    Ok(ewkb)
}

#[cfg(feature = "serde")]
impl serde::Serialize for GeographyPoint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut point = serializer.serialize_struct("GeographyPoint", 2)?;
        point.serialize_field("lat", &self.lat)?;
        point.serialize_field("lng", &self.lng)?;
        point.end()
    }
}

#[cfg(test)]
mod tests {
    use super::super::param::Parameters;
    use super::*;

    const POINT: GeographyPoint = GeographyPoint::new(-36.8485, 174.7633);
    const LITTLE_ENDIAN: [u8; POINT_LEN] = [
        1, 1, 0, 0, 0x20, 0xe6, 0x10, 0, 0, 0x2d, 0x21, 0x1f, 0xf4, 0x6c, 0xd8, 0x65, 0x40, 0xf8,
        0x53, 0xe3, 0xa5, 0x9b, 0x6c, 0x42, 0xc0,
    ];
    const BIG_ENDIAN: [u8; POINT_LEN] = [
        0, 0x20, 0, 0, 1, 0, 0, 0x10, 0xe6, 0x40, 0x65, 0xd8, 0x6c, 0xf4, 0x1f, 0x21, 0x2d, 0xc0,
        0x42, 0x6c, 0x9b, 0xa5, 0xe3, 0x53, 0xf8,
    ];

    #[test]
    fn binds_wgs84_ewkb_with_an_inferred_or_supplied_oid() {
        let geography = ParamType::from_code(42_001);
        let mut buffer = Vec::new();
        for ty in [ParamType::Infer, geography] {
            let parameters = Parameters::new(&[&POINT], Some(&[ty]), &mut buffer).unwrap();
            let encoded = &parameters.as_slice()[0];
            assert_eq!(encoded.ty, ty);
            assert_eq!(encoded.format, FieldFormat::Binary);
            assert_eq!(encoded.bytes(&buffer), Some(LITTLE_ENDIAN.as_slice()));
        }

        let missing = None::<GeographyPoint>;
        let parameters = Parameters::new(&[&missing], Some(&[geography]), &mut buffer).unwrap();
        let encoded = &parameters.as_slice()[0];
        assert_eq!(encoded.ty, geography);
        assert_eq!(encoded.bytes(&buffer), None);
    }

    #[test]
    fn decodes_binary_and_hex_ewkb_in_both_byte_orders() {
        for bytes in [LITTLE_ENDIAN, BIG_ENDIAN] {
            let field = Field::new(Some(&bytes), FieldFormat::Binary);
            assert_eq!(GeographyPoint::try_from(field).unwrap(), POINT);
        }

        for text in [
            b"0101000020E61000002D211FF46CD86540F853E3A59B6C42C0".as_slice(),
            b"\\x0020000001000010e64065d86cf41f212dc0426c9ba5e353f8",
        ] {
            let field = Field::new(Some(text), FieldFormat::Text);
            assert_eq!(GeographyPoint::try_from(field).unwrap(), POINT);
        }
    }

    #[test]
    fn rejects_malformed_ewkb_and_preserves_sql_null() {
        for (offset, wrong) in [(0, 2), (1, 2), (4, 0), (4, 0xa0), (5, 0)] {
            let mut bytes = LITTLE_ENDIAN;
            bytes[offset] = wrong;
            let field = Field::new(Some(&bytes), FieldFormat::Binary);
            assert!(matches!(
                GeographyPoint::from_sql(field),
                Err(Error::DecodeField { .. })
            ));
        }
        let oversized = [LITTLE_ENDIAN.as_slice(), &[0]].concat();
        for bytes in [&LITTLE_ENDIAN[..24], oversized.as_slice()] {
            let field = Field::new(Some(bytes), FieldFormat::Binary);
            assert!(matches!(
                GeographyPoint::from_sql(field),
                Err(Error::DecodeField { .. })
            ));
        }
        for text in [
            b"0".as_slice(),
            b"0101000020E61000002D211FF46CD86540F853E3A59B6C42CG",
        ] {
            let field = Field::new(Some(text), FieldFormat::Text);
            assert!(matches!(
                GeographyPoint::from_sql(field),
                Err(Error::DecodeField { .. })
            ));
        }

        let null = Field::new(None, FieldFormat::Binary);
        assert!(matches!(
            GeographyPoint::from_sql(null),
            Err(Error::NullField)
        ));
        assert_eq!(Option::<GeographyPoint>::from_sql(null).unwrap(), None);
    }

    #[cfg(all(feature = "serde", feature = "json"))]
    #[test]
    fn serializes_latitude_and_longitude_fields() {
        assert_eq!(
            serde_json::to_string(&POINT).unwrap(),
            r#"{"lat":-36.8485,"lng":174.7633}"#
        );
    }
}
