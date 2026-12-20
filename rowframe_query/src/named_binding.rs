use rowframe::Error;
#[cfg(feature = "postgres-array")]
use rowframe::postgres::PostgresTypeOids;
use rowframe::postgres::{EncodedParameter, ParamType, ParameterBuffer, ToSql};

/// A Rust value whose native encoder supplies the inferred PostgreSQL type.
pub trait NamedParameter<Kind>: ToSql + Sync {}

macro_rules! named_parameters {
    ($($kind:ident => $($value:ty),+;)*) => {
        $(
            #[doc = concat!("Type witness for a named `", stringify!($kind), "` parameter.")]
            pub struct $kind;
            $(impl NamedParameter<$kind> for $value {})+
        )*
    };
}

named_parameters! {
    Boolean => bool;
    SmallInt => i16;
    Integer => i32;
    BigInt => i64;
    Real => f32;
    DoublePrecision => f64;
    Text => String, &str;
    Bytes => Vec<u8>, &[u8];
}

#[cfg(feature = "chrono")]
/// Type witness for a timestamp with a time zone, decoded as UTC.
pub struct TimestampTz;

#[cfg(feature = "chrono")]
impl<Tz: rowframe::codec::TimeZone> NamedParameter<TimestampTz> for rowframe::codec::DateTime<Tz> where
    Tz::Offset: Sync
{
}

#[cfg(all(feature = "chrono", feature = "postgres-array"))]
/// Type witness for an array of timestamps with time zones.
pub struct TimestampTzArray;

#[cfg(all(feature = "chrono", feature = "postgres-array"))]
impl<T: NamedParameter<TimestampTz>> NamedParameter<TimestampTzArray>
    for rowframe::postgres::PgArray<T>
{
}

#[cfg(all(feature = "chrono", feature = "postgres-array"))]
impl<T: NamedParameter<TimestampTz>> NamedParameter<TimestampTzArray>
    for rowframe::postgres::PgArrayRef<'_, T>
{
}

#[cfg(feature = "json")]
named_parameters! {
    Json => rowframe::codec::JsonValue, &rowframe::codec::JsonRawValue, Box<rowframe::codec::JsonRawValue>;
}

#[cfg(all(feature = "json", feature = "postgres-array"))]
/// Type witness for PostgreSQL arrays of raw or parsed JSON parameters.
pub struct JsonArray;

#[cfg(all(feature = "json", feature = "postgres-array"))]
impl<T: NamedParameter<Json>> NamedParameter<JsonArray> for rowframe::postgres::PgArray<T> {}

#[cfg(all(feature = "json", feature = "postgres-array"))]
impl<T: NamedParameter<Json>> NamedParameter<JsonArray> for rowframe::postgres::PgArrayRef<'_, T> {}

impl<const N: usize> NamedParameter<Bytes> for [u8; N] {}
impl<Kind, T: NamedParameter<Kind>> NamedParameter<Kind> for &T {}
impl<Kind, T: NamedParameter<Kind>> NamedParameter<Kind> for Option<T> {}

/// Check that a named field can supply the inferred SQL type and borrow its encoder.
pub fn bind_named<Kind, T: NamedParameter<Kind>>(value: &T) -> &(dyn ToSql + Sync) {
    value
}

/// A value of the mapped Rust type, optionally borrowed or nullable.
pub trait CodecParameter<Mapped>: ToSql + Sync {}

impl<T: ToSql + Sync> CodecParameter<T> for T {}
impl<T: ToSql + Sync> CodecParameter<T> for &T {}
impl<T: ToSql + Sync> CodecParameter<T> for Option<T> {}
impl<T: ToSql + Sync> CodecParameter<T> for Option<&T> {}
impl<T: ToSql + Sync> CodecParameter<T> for &Option<T> {}
impl<T: ToSql + Sync> CodecParameter<T> for &Option<&T> {}

#[cfg(feature = "postgres-array")]
mod array_parameters {
    use super::{CodecParameter, ToSql};
    use rowframe::postgres::{PgArray, PgArrayRef};

    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for PgArrayRef<'_, T> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for PgArrayRef<'_, Option<T>> {}
    impl CodecParameter<PgArray<Option<String>>> for PgArrayRef<'_, &str> {}

    // PostgreSQL arrays can contain NULLs regardless of the column's
    // nullability. Nonnullable elements are also valid when binding.
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for PgArray<T> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for &PgArray<T> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for Option<PgArray<T>> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for Option<&PgArray<T>> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for &Option<PgArray<T>> {}
    impl<T: ToSql + Sync> CodecParameter<PgArray<Option<T>>> for &Option<&PgArray<T>> {}
}

/// Borrow a mapped codec after checking the field type, references and optionality.
pub fn bind_codec<Mapped, T: CodecParameter<Mapped>>(value: &T) -> &(dyn ToSql + Sync) {
    value
}

/// A codec with the exact wire type selected by the analyzer.
pub struct TypedParameter<'a>(pub &'a (dyn ToSql + Sync), pub ParamType);

impl ToSql for TypedParameter<'_> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        self.0.encode_for(self.1, out)
    }
}

#[cfg(feature = "postgres-array")]
/// Bind a user-defined array with both the array and element OIDs from the active database.
pub struct ArrayParameter<'a>(pub &'a (dyn ToSql + Sync), pub PostgresTypeOids);

#[cfg(feature = "postgres-array")]
impl ToSql for ArrayParameter<'_> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        let array = self.1.array.ok_or(Error::InvalidInput(
            "registered PostgreSQL type has no array type",
        ))?;
        out.encode_array(self.0, array, self.1.scalar)
    }
}

#[cfg(feature = "postgres-postgis")]
/// Type checks for named spatial parameters emitted by the query macro.
pub mod spatial {
    use rowframe::postgres::postgis;

    use super::ToSql;

    /// A Rust spatial value that can encode the expected PostGIS type.
    pub trait SpatialParameter<Kind>: ToSql + Sync {}

    impl<Kind, T: SpatialParameter<Kind>> SpatialParameter<Kind> for &T {}
    impl<Kind, T: SpatialParameter<Kind>> SpatialParameter<Kind> for Option<T> {}

    macro_rules! spatial_parameters {
        ($($kind:ident => $($value:ty),+;)*) => {
            $(
                #[doc = concat!("Type witness for a PostGIS `", stringify!($kind), "` parameter.")]
                pub struct $kind;
                $(impl SpatialParameter<$kind> for $value {})+
            )*
        };
    }

    spatial_parameters! {
        Geometry => postgis::Geometry, postgis::GeometryRef<'_>;
        Geography => postgis::Geography, postgis::GeographyRef<'_>;
        Box2d => postgis::Box2d;
        Box3d => postgis::Box3d;
        GeometryDump => postgis::GeometryDump<'_>;
    }
    #[cfg(feature = "postgres-postgis-raster")]
    spatial_parameters! {
        Raster => postgis::Raster, postgis::RasterRef<'_>;
        GeomVal => postgis::GeomVal<'_>;
        AddBandArg => postgis::AddBandArg;
        RastBandArg => postgis::RastBandArg<'_>;
        ReclassArg => postgis::ReclassArg;
        SummaryStats => postgis::SummaryStats;
        UnionArg => postgis::UnionArg;
    }
    #[cfg(feature = "postgres-postgis-topology")]
    spatial_parameters! {
        TopoGeometry => postgis::TopoGeometry;
        TopoElement => postgis::TopoElement;
        TopoElementArray => postgis::TopoElementArray;
    }

    #[cfg(feature = "postgres-array")]
    /// Expected parameter type for an array of spatial values of the same kind.
    pub struct Array<Kind>(std::marker::PhantomData<Kind>);

    #[cfg(feature = "postgres-array")]
    impl<Kind, T: SpatialParameter<Kind>> SpatialParameter<Array<Kind>>
        for rowframe::postgres::PgArray<T>
    {
    }

    /// Borrow a spatial field after checking the SQL parameter kind.
    pub fn bind<Kind, T: SpatialParameter<Kind>>(value: &T) -> &(dyn ToSql + Sync) {
        value
    }
}
