use super::*;

macro_rules! shape_views {
    ($(($name:ident, $geometry_type:ident, $accessor:ident, $item:ty, $project:expr)),+ $(,)?) => {
        /// A concrete borrowed PostGIS shape.
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[non_exhaustive]
        pub enum GeometryShape<'row> {
            $(
                #[doc = concat!("A PostGIS ", stringify!($geometry_type), ".")]
                $geometry_type($name<'row>),
            )+
        }

        impl<'row> GeometryRef<'row> {
            /// Project this geometry to its concrete shape.
            pub const fn shape(self) -> GeometryShape<'row> {
                match self.geometry_type() {
                    $(GeometryType::$geometry_type => GeometryShape::$geometry_type($name(self)),)+
                }
            }
        }

        $(
            #[doc = concat!("A borrowed PostGIS ", stringify!($geometry_type), ".")]
            #[derive(Clone, Copy, Debug, Eq, PartialEq)]
            pub struct $name<'row>(GeometryRef<'row>);

            impl<'row> $name<'row> {
                /// View the geometry including its type, dimensions, and spatial reference.
                pub const fn as_geometry(self) -> GeometryRef<'row> {
                    self.0
                }

                #[doc = concat!("Project this shape's ", stringify!($accessor), ".")]
                pub fn $accessor(self) -> $item {
                    ($project)(self.0)
                }
            }

            impl<'row> TryFrom<GeometryRef<'row>> for $name<'row> {
                type Error = Error;

                fn try_from(geometry: GeometryRef<'row>) -> Result<Self, Self::Error> {
                    match geometry.shape() {
                        GeometryShape::$geometry_type(shape) => Ok(shape),
                        _ => Err(Error::DecodeField { target: stringify!($name) }),
                    }
                }
            }

            impl<'row> FromSql<'row> for $name<'row> {
                fn from_sql(field: Field<'row>) -> Result<Self, Error> {
                    GeometryRef::from_sql(field)?.try_into()
                }
            }

            impl ToSql for $name<'_> {
                fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
                    self.0.encode(out)
                }
            }

            #[cfg(feature = "serde")]
            impl serde::Serialize for $name<'_> {
                fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    self.0.serialize(serializer)
                }
            }
        )+
    };
}

fn coordinates(geometry: GeometryRef<'_>) -> Coordinates<'_> {
    geometry.coordinates().expect("coordinate geometry")
}

fn rings(geometry: GeometryRef<'_>) -> Rings<'_> {
    geometry.rings().expect("ring geometry")
}

fn geometries(geometry: GeometryRef<'_>) -> Geometries<'_> {
    geometry.geometries().expect("nested geometry")
}

shape_views!(
    (
        PointRef,
        Point,
        coordinate,
        Option<Coordinate>,
        GeometryRef::point
    ),
    (
        LineStringRef,
        LineString,
        coordinates,
        Coordinates<'row>,
        coordinates
    ),
    (PolygonRef, Polygon, rings, Rings<'row>, rings),
    (
        MultiPointRef,
        MultiPoint,
        geometries,
        Geometries<'row>,
        geometries
    ),
    (
        MultiLineStringRef,
        MultiLineString,
        geometries,
        Geometries<'row>,
        geometries
    ),
    (
        MultiPolygonRef,
        MultiPolygon,
        geometries,
        Geometries<'row>,
        geometries
    ),
    (
        GeometryCollectionRef,
        GeometryCollection,
        geometries,
        Geometries<'row>,
        geometries
    ),
    (
        CircularStringRef,
        CircularString,
        coordinates,
        Coordinates<'row>,
        coordinates
    ),
    (
        CompoundCurveRef,
        CompoundCurve,
        curves,
        Geometries<'row>,
        geometries
    ),
    (
        CurvePolygonRef,
        CurvePolygon,
        rings,
        Geometries<'row>,
        geometries
    ),
    (
        MultiCurveRef,
        MultiCurve,
        curves,
        Geometries<'row>,
        geometries
    ),
    (
        MultiSurfaceRef,
        MultiSurface,
        surfaces,
        Geometries<'row>,
        geometries
    ),
    (
        PolyhedralSurfaceRef,
        PolyhedralSurface,
        faces,
        Geometries<'row>,
        geometries
    ),
    (TinRef, Tin, triangles, Geometries<'row>, geometries),
    (TriangleRef, Triangle, rings, Rings<'row>, rings),
    (NurbsCurveRef, NurbsCurve, control_points, ControlPoints<'row>, |geometry| nurbs::view(geometry).points),
);

impl<'row> GeographyRef<'row> {
    /// Project this geography to its concrete shape.
    pub const fn shape(self) -> GeometryShape<'row> {
        self.0.shape()
    }
}

impl<'row> NurbsCurveRef<'row> {
    /// The degree of the spline.
    pub fn degree(self) -> u32 {
        nurbs::view(self.0).degree
    }

    /// Iterate the knot vector.
    pub fn knots(self) -> Knots<'row> {
        nurbs::view(self.0).knots
    }
}
