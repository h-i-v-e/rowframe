//! PostgreSQL codecs and borrowed views for PostGIS spatial values.

mod auxiliary;
mod composite;
mod geometry;
#[cfg(feature = "postgres-postgis-raster")]
mod raster;
#[cfg(feature = "postgres-postgis-topology")]
mod topology;

pub use auxiliary::{Box2d, Box3d, GeometryDump, GeometryPath};
#[cfg(feature = "serde")]
pub use geometry::GeoJson;
pub use geometry::{
    CircularStringRef, CompoundCurveRef, ControlPoint, ControlPoints, Coordinate, Coordinates,
    CurvePolygonRef, Dimensions, Geography, GeographyRef, Geometries, Geometry,
    GeometryCollectionRef, GeometryRef, GeometryShape, GeometryType, Knots, LineStringRef,
    MultiCurveRef, MultiLineStringRef, MultiPointRef, MultiPolygonRef, MultiSurfaceRef,
    NurbsCurveRef, PointRef, PolygonRef, PolyhedralSurfaceRef, Rings, TinRef, TriangleRef,
};

#[cfg(feature = "postgres-postgis-raster")]
pub use raster::{
    AddBandArg, ExternalRasterBandRef, GeomVal, RastBandArg, Raster, RasterBandRef, RasterMetadata,
    RasterPixelType, RasterRef, ReclassArg, SummaryStats, UnionArg,
};
#[cfg(feature = "postgres-postgis-topology")]
pub use topology::{
    GetFaceEdgesResult, TopoElement, TopoElementArray, TopoGeometry, ValidateTopologyResult,
};
