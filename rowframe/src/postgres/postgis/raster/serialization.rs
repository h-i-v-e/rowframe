use serde::ser::{Serialize, SerializeStruct, Serializer};

use super::*;

macro_rules! serialize_record {
    ($target:ty, $name:literal, $count:literal, |$self:ident| {$($field:ident: $value:expr),+ $(,)?}) => {
        impl Serialize for $target {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let $self = self;
                let mut record = serializer.serialize_struct($name, $count)?;
                $(record.serialize_field(stringify!($field), &$value)?;)+
                record.end()
            }
        }
    };
}

impl Serialize for Raster {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().serialize(serializer)
    }
}

serialize_record!(RasterRef<'_>, "Raster", 2, |raster| {
    metadata: raster.metadata(),
    bands: Bands(*raster),
});

serialize_record!(RasterMetadata, "RasterMetadata", 10, |metadata| {
    width: metadata.width,
    height: metadata.height,
    band_count: metadata.band_count,
    srid: metadata.srid,
    scale_x: Float(metadata.scale_x),
    scale_y: Float(metadata.scale_y),
    upper_left_x: Float(metadata.upper_left_x),
    upper_left_y: Float(metadata.upper_left_y),
    skew_x: Float(metadata.skew_x),
    skew_y: Float(metadata.skew_y),
});

serialize_record!(RasterBandRef<'_>, "RasterBand", 5, |band| {
    pixel_type: band.pixel_type(),
    nodata: band.nodata().map(Float),
    is_nodata: band.is_nodata(),
    pixels: Pixels(*band),
    external: band.external(),
});

serialize_record!(ExternalRasterBandRef<'_>, "ExternalRasterBand", 2, |external| {
    index: external.index(),
    path: PathBytes(external.path),
});

serialize_record!(GeomVal<'_>, "GeomVal", 2, |record| {
    geom: record.geom,
    val: record.val.map(Float),
});

serialize_record!(AddBandArg, "AddBandArg", 4, |record| {
    index: record.index,
    pixeltype: record.pixeltype,
    initialvalue: record.initialvalue.map(Float),
    nodataval: record.nodataval.map(Float),
});

serialize_record!(RastBandArg<'_>, "RastBandArg", 2, |record| {
    rast: record.rast,
    nband: record.nband,
});

serialize_record!(ReclassArg, "ReclassArg", 4, |record| {
    nband: record.nband,
    reclassexpr: record.reclassexpr,
    pixeltype: record.pixeltype,
    nodataval: record.nodataval.map(Float),
});

serialize_record!(SummaryStats, "SummaryStats", 6, |record| {
    count: record.count,
    sum: record.sum.map(Float),
    mean: record.mean.map(Float),
    stddev: record.stddev.map(Float),
    min: record.min.map(Float),
    max: record.max.map(Float),
});

serialize_record!(UnionArg, "UnionArg", 2, |record| {
    nband: record.nband,
    uniontype: record.uniontype,
});

impl Serialize for RasterPixelType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

struct Bands<'row>(RasterRef<'row>);

impl Serialize for Bands<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.bands())
    }
}

struct Pixels<'row>(RasterBandRef<'row>);

impl Serialize for Pixels<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.pixels() {
            Some(pixels) => serializer.collect_seq(pixels.map(Float)),
            None => serializer.serialize_none(),
        }
    }
}

struct PathBytes<'row>(Wire<'row>);

impl Serialize for PathBytes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq((0..self.0.len()).map(|offset| self.0.byte(offset)))
    }
}

struct Float(f64);

impl Serialize for Float {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Preserve distinctions that serializers such as JSON otherwise lose.
        match self.0 {
            value if value.is_nan() => serializer.serialize_str("NaN"),
            f64::INFINITY => serializer.serialize_str("Infinity"),
            f64::NEG_INFINITY => serializer.serialize_str("-Infinity"),
            value => serializer.serialize_f64(value),
        }
    }
}
