use crate::postgres::{EncodedParameter, ParamType, ParameterBuffer, PostgresFormat, ToSql};
use crate::{Error, Field, FieldFormat, FromSql};

use super::super::{
    GeometryRef,
    composite::{Composite, write_display},
};
use super::{RasterRef, Wire, write_wkb_hex};

const INT4: u32 = 23;
const INT8: u32 = 20;
const FLOAT8: u32 = 701;
const TEXT: u32 = 25;

/// PostGIS `geomval`, as returned by raster polygon and pixel functions.
///
/// Geometry bytes can borrow from either binary or text result buffers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GeomVal<'row> {
    /// The geometry for the pixel or pixel region.
    pub geom: Option<GeometryRef<'row>>,
    /// The associated pixel value.
    pub val: Option<f64>,
}

impl<'row> FromSql<'row> for GeomVal<'row> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 2, "GeomVal")?;
        let value = Self {
            geom: Option::from_sql(record.next(None)?)?,
            val: Option::from_sql(record.next(Some(FLOAT8))?)?,
        };
        record.finish()?;
        Ok(value)
    }
}

impl ToSql for GeomVal<'_> {
    fn encode<'value>(
        &'value self,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'value>, Error> {
        out.write(b"(")?;
        if let Some(geom) = self.geom {
            write_display(out, &geom)?;
        }
        out.write(b",")?;
        if let Some(val) = self.val {
            write_display(out, &val)?;
        }
        out.write(b")")?;
        Ok(EncodedParameter::written(
            ParamType::Infer,
            FieldFormat::Text,
        ))
    }

    fn null_format() -> PostgresFormat {
        PostgresFormat::Text
    }
}

/// PostGIS `addbandarg` for defining a band to add with `ST_AddBand`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AddBandArg {
    /// One-based destination band index. A missing index appends the band.
    pub index: Option<i32>,
    /// Pixel-type name, such as `8BUI`.
    pub pixeltype: Option<String>,
    /// Initial value for each pixel.
    pub initialvalue: Option<f64>,
    /// Optional value that marks a missing pixel.
    pub nodataval: Option<f64>,
}

impl FromSql<'_> for AddBandArg {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 4, "AddBandArg")?;
        let value = Self {
            index: Option::from_sql(record.next(Some(INT4))?)?,
            pixeltype: read_text(&mut record, "AddBandArg")?,
            initialvalue: Option::from_sql(record.next(Some(FLOAT8))?)?,
            nodataval: Option::from_sql(record.next(Some(FLOAT8))?)?,
        };
        record.finish()?;
        Ok(value)
    }
}

impl ToSql for AddBandArg {
    fn encode<'value>(
        &'value self,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'value>, Error> {
        let index = self.index.map(i32::to_be_bytes);
        let initialvalue = self.initialvalue.map(f64::to_be_bytes);
        let nodataval = self.nodataval.map(f64::to_be_bytes);
        binary_record(
            out,
            [
                (INT4, index.as_ref().map(<[_; 4]>::as_slice)),
                (TEXT, self.pixeltype.as_deref().map(str::as_bytes)),
                (FLOAT8, initialvalue.as_ref().map(<[_; 8]>::as_slice)),
                (FLOAT8, nodataval.as_ref().map(<[_; 8]>::as_slice)),
            ],
        )
    }
}

/// PostGIS `rastbandarg`, a raster and a band selection.
///
/// Use text format for native SQL results because PostGIS exposes raster
/// values via HexWKB text. The raster bytes can borrow from the record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RastBandArg<'row> {
    /// Source raster.
    pub rast: Option<RasterRef<'row>>,
    /// One-based source band index.
    pub nband: Option<i32>,
}

impl<'row> FromSql<'row> for RastBandArg<'row> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 2, "RastBandArg")?;
        let value = Self {
            rast: Option::from_sql(record.next(None)?)?,
            nband: Option::from_sql(record.next(Some(INT4))?)?,
        };
        record.finish()?;
        Ok(value)
    }
}

impl ToSql for RastBandArg<'_> {
    fn encode<'value>(
        &'value self,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'value>, Error> {
        out.write(b"(")?;
        if let Some(rast) = self.rast {
            match rast.wire {
                Wire::Binary(wkb) => write_wkb_hex(wkb, out)?,
                Wire::Hex(hex) => out.write(hex.as_bytes())?,
            }
        }
        out.write(b",")?;
        if let Some(nband) = self.nband {
            write_display(out, &nband)?;
        }
        out.write(b")")?;
        Ok(EncodedParameter::written(
            ParamType::Infer,
            FieldFormat::Text,
        ))
    }

    fn null_format() -> PostgresFormat {
        PostgresFormat::Text
    }
}

/// PostGIS `reclassarg`, used by `ST_Reclass`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReclassArg {
    /// One-based source band index.
    pub nband: Option<i32>,
    /// PostGIS reclassification expression, such as `[0-100]:1,(100-255]:2`.
    pub reclassexpr: Option<String>,
    /// Destination pixel-type name.
    pub pixeltype: Option<String>,
    /// Nodata value for the reclassified band.
    pub nodataval: Option<f64>,
}

impl FromSql<'_> for ReclassArg {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 4, "ReclassArg")?;
        let value = Self {
            nband: Option::from_sql(record.next(Some(INT4))?)?,
            reclassexpr: read_text(&mut record, "ReclassArg")?,
            pixeltype: read_text(&mut record, "ReclassArg")?,
            nodataval: Option::from_sql(record.next(Some(FLOAT8))?)?,
        };
        record.finish()?;
        Ok(value)
    }
}

impl ToSql for ReclassArg {
    fn encode<'value>(
        &'value self,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'value>, Error> {
        let nband = self.nband.map(i32::to_be_bytes);
        let nodataval = self.nodataval.map(f64::to_be_bytes);
        binary_record(
            out,
            [
                (INT4, nband.as_ref().map(<[_; 4]>::as_slice)),
                (TEXT, self.reclassexpr.as_deref().map(str::as_bytes)),
                (TEXT, self.pixeltype.as_deref().map(str::as_bytes)),
                (FLOAT8, nodataval.as_ref().map(<[_; 8]>::as_slice)),
            ],
        )
    }
}

/// PostGIS `summarystats`, returned by raster summary functions.
///
/// Fields may be SQL NULL, for example when no pixels contribute to the
/// aggregate.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SummaryStats {
    /// Number of contributing pixels.
    pub count: Option<i64>,
    /// Sum of the pixel values.
    pub sum: Option<f64>,
    /// Mean pixel value.
    pub mean: Option<f64>,
    /// Standard deviation.
    pub stddev: Option<f64>,
    /// Minimum pixel value.
    pub min: Option<f64>,
    /// Maximum pixel value.
    pub max: Option<f64>,
}

impl FromSql<'_> for SummaryStats {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 6, "SummaryStats")?;
        let value = Self {
            count: Option::from_sql(record.next(Some(INT8))?)?,
            sum: Option::from_sql(record.next(Some(FLOAT8))?)?,
            mean: Option::from_sql(record.next(Some(FLOAT8))?)?,
            stddev: Option::from_sql(record.next(Some(FLOAT8))?)?,
            min: Option::from_sql(record.next(Some(FLOAT8))?)?,
            max: Option::from_sql(record.next(Some(FLOAT8))?)?,
        };
        record.finish()?;
        Ok(value)
    }
}

impl ToSql for SummaryStats {
    fn encode<'value>(
        &'value self,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'value>, Error> {
        let count = self.count.map(i64::to_be_bytes);
        let sum = self.sum.map(f64::to_be_bytes);
        let mean = self.mean.map(f64::to_be_bytes);
        let stddev = self.stddev.map(f64::to_be_bytes);
        let min = self.min.map(f64::to_be_bytes);
        let max = self.max.map(f64::to_be_bytes);
        binary_record(
            out,
            [
                (INT8, count.as_ref().map(<[_; 8]>::as_slice)),
                (FLOAT8, sum.as_ref().map(<[_; 8]>::as_slice)),
                (FLOAT8, mean.as_ref().map(<[_; 8]>::as_slice)),
                (FLOAT8, stddev.as_ref().map(<[_; 8]>::as_slice)),
                (FLOAT8, min.as_ref().map(<[_; 8]>::as_slice)),
                (FLOAT8, max.as_ref().map(<[_; 8]>::as_slice)),
            ],
        )
    }
}

/// PostGIS `unionarg`, specifying a band and how to combine overlapping pixels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnionArg {
    /// One-based source band index.
    pub nband: Option<i32>,
    /// PostGIS union type, such as `LAST` or `SUM`.
    pub uniontype: Option<String>,
}

impl FromSql<'_> for UnionArg {
    fn from_sql(field: Field<'_>) -> Result<Self, Error> {
        let mut record = Composite::new(field, 2, "UnionArg")?;
        let value = Self {
            nband: Option::from_sql(record.next(Some(INT4))?)?,
            uniontype: read_text(&mut record, "UnionArg")?,
        };
        record.finish()?;
        Ok(value)
    }
}

impl ToSql for UnionArg {
    fn encode<'value>(
        &'value self,
        out: &mut ParameterBuffer<'_>,
    ) -> Result<EncodedParameter<'value>, Error> {
        let nband = self.nband.map(i32::to_be_bytes);
        binary_record(
            out,
            [
                (INT4, nband.as_ref().map(<[_; 4]>::as_slice)),
                (TEXT, self.uniontype.as_deref().map(str::as_bytes)),
            ],
        )
    }
}

macro_rules! field_conversion {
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

field_conversion!(
    GeomVal<'row>,
    AddBandArg,
    RastBandArg<'row>,
    ReclassArg,
    SummaryStats,
    UnionArg
);

fn read_text(record: &mut Composite<'_>, target: &'static str) -> Result<Option<String>, Error> {
    record
        .next_owned(Some(TEXT))?
        .map(|bytes| {
            String::from_utf8(bytes.into_owned()).map_err(|_| Error::DecodeField { target })
        })
        .transpose()
}

fn binary_record<'value, const N: usize>(
    out: &mut ParameterBuffer<'_>,
    fields: [(u32, Option<&[u8]>); N],
) -> Result<EncodedParameter<'value>, Error> {
    out.write(&(N as u32).to_be_bytes())?;
    for (oid, bytes) in fields {
        out.write(&oid.to_be_bytes())?;
        if let Some(bytes) = bytes {
            let len = i32::try_from(bytes.len())
                .map_err(|_| Error::InvalidInput("PostgreSQL composite field is too large"))?;
            out.write(&len.to_be_bytes())?;
            out.write(bytes)?;
        } else {
            out.write(&(-1_i32).to_be_bytes())?;
        }
    }
    Ok(EncodedParameter::written(
        ParamType::Infer,
        FieldFormat::Binary,
    ))
}
