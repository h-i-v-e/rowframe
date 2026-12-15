//! Read and bind PostGIS spatial values using the `postgres-postgis` feature.
//!
//! [`GeometryRef`] and [`GeographyRef`] borrow EWKB. Inspect the shape and
//! iterate coordinates while the input remains alive. Call
//! [`GeometryRef::try_to_owned`] to keep a geometry after releasing the row.
//! The SRID describes the coordinate reference system. Assigning an SRID
//! does not transform coordinates.
//!
//! ```
//! use rowframe::postgres::postgis::{Coordinate, Geometry, GeometryRef, GeometryType};
//!
//! let position = Coordinate::xy(174.76, -36.85);
//! let point = Geometry::point(position, Some(4326));
//! let view = GeometryRef::from_ewkb(point.as_ewkb())?;
//! assert_eq!(view.geometry_type(), GeometryType::Point);
//! assert_eq!(view.srid(), Some(4326));
//! assert_eq!(view.point(), Some(position));
//! # Ok::<(), rowframe::Error>(())
//! ```
//!
//! Enable `postgres-postgis-raster` for raster bands and pixels, or
//! `postgres-postgis-topology` for topology identifiers and composite results.
//! These features enable the Rust codecs. Install the corresponding extensions
//! in the database separately.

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
