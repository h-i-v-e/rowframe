use serde::{
    Serialize, Serializer,
    ser::{SerializeSeq, SerializeStruct},
};

use super::{
    ControlPoint, ControlPoints, Coordinate, Coordinates, Dimensions, Error, Geography,
    GeographyRef, Geometries, Geometry, GeometryRef, GeometryType, Knots, Layout, Rings, nurbs,
};

impl Serialize for GeometryType {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl Serialize for Dimensions {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl Serialize for Coordinate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = 2 + usize::from(self.z.is_some()) + usize::from(self.m.is_some());
        let mut seq = serializer.serialize_seq(Some(len))?;
        for value in self.ordinates() {
            seq.serialize_element(&Ordinate(value))?;
        }
        seq.end()
    }
}

struct Ordinate(f64);

impl Serialize for Ordinate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let value = self.0;
        if value.is_finite() {
            serializer.serialize_f64(value)
        } else if value.is_nan() {
            serializer.serialize_str("NaN")
        } else if value.is_sign_negative() {
            serializer.serialize_str("-Infinity")
        } else {
            serializer.serialize_str("Infinity")
        }
    }
}

impl Serialize for ControlPoint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut point = serializer.serialize_struct("ControlPoint", 2)?;
        point.serialize_field("coordinate", &self.coordinate)?;
        point.serialize_field("weight", &self.weight.map(Ordinate))?;
        point.end()
    }
}

impl Serialize for ControlPoints<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.clone())
    }
}

impl Serialize for Knots<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.clone().map(Ordinate))
    }
}

impl Serialize for Coordinates<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.clone())
    }
}

impl Serialize for Rings<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.clone())
    }
}

impl Serialize for Geometries<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.clone())
    }
}

struct PointCoordinates(Option<Coordinate>);

impl Serialize for PointCoordinates {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            Some(position) => position.serialize(serializer),
            None => serializer.serialize_seq(Some(0))?.end(),
        }
    }
}

impl Serialize for GeometryRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let layout = self.geometry_type().layout();
        let field_count = if matches!(layout, Layout::NurbsCurve) {
            7
        } else {
            5
        };
        let mut output = serializer.serialize_struct("SpatialGeometry", field_count)?;
        output.serialize_field("type", &self.geometry_type())?;
        output.serialize_field("srid", &self.srid())?;
        output.serialize_field("dimensions", &self.dimensions())?;
        output.serialize_field("empty", &self.is_empty())?;

        match layout {
            Layout::Point => {
                output.serialize_field("coordinates", &PointCoordinates(self.point()))?
            }
            Layout::Coordinates => output.serialize_field(
                "coordinates",
                &self.coordinates().expect("coordinate geometry"),
            )?,
            Layout::Rings => {
                output.serialize_field("coordinates", &self.rings().expect("ring geometry"))?
            }
            Layout::NurbsCurve => {
                let curve = nurbs::view(*self);
                output.serialize_field("degree", &curve.degree)?;
                output.serialize_field("control_points", &curve.points)?;
                output.serialize_field("knots", &curve.knots)?;
            }
            Layout::Geometries => output
                .serialize_field("geometries", &self.geometries().expect("nested geometry"))?,
        }
        output.end()
    }
}

impl Serialize for Geometry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().serialize(serializer)
    }
}

impl Serialize for GeographyRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_geometry().serialize(serializer)
    }
}

impl Serialize for Geography {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().serialize(serializer)
    }
}

/// A checked, borrowed GeoJSON geometry serializer.
///
/// Use `as_geojson` on a geometry or geography to check that the value uses
/// SRID 4326, finite XY or XYZ coordinates, and GeoJSON geometry types.
/// Spatial processing such as ring reorientation and antimeridian cutting
/// remains a separate operation.
#[derive(Clone, Copy, Debug)]
pub struct GeoJson<'row>(GeometryRef<'row>);

impl<'row> GeoJson<'row> {
    pub(super) fn new(geometry: GeometryRef<'row>) -> Result<Self, Error> {
        check_geojson(geometry)?;
        Ok(Self(geometry))
    }
}

const INVALID_COORDINATE: Error = Error::InvalidInput("GeoJSON requires finite coordinates");

fn check_geojson(geometry: GeometryRef<'_>) -> Result<(), Error> {
    if geometry.srid() != Some(4326) {
        return Err(Error::InvalidInput("GeoJSON requires SRID 4326"));
    }
    if geometry.dimensions().has_m() {
        return Err(Error::InvalidInput(
            "GeoJSON cannot represent measured ordinates",
        ));
    }

    let check_coordinate = |coord: Coordinate| {
        coord
            .ordinates()
            .all(f64::is_finite)
            .then_some(())
            .ok_or(INVALID_COORDINATE)
    };
    use GeometryType::*;
    match geometry.geometry_type() {
        Point => geometry.point().map_or(Ok(()), check_coordinate),
        LineString => {
            let mut coordinates = geometry.coordinates().expect("line string coordinates");
            if coordinates.len() == 1 {
                return Err(Error::InvalidInput(
                    "GeoJSON LineString requires two or more positions",
                ));
            }
            coordinates.try_for_each(check_coordinate)
        }
        Polygon => geometry
            .rings()
            .expect("polygon rings")
            .try_for_each(|mut ring| {
                let mut closed = false;
                if ring.len() >= 4 {
                    let first = ring.next().expect("non-empty ring");
                    check_coordinate(first)?;
                    let mut last = first;
                    for coordinate in ring {
                        check_coordinate(coordinate)?;
                        last = coordinate;
                    }
                    closed = first == last;
                }
                if !closed {
                    return Err(Error::InvalidInput(
                        "GeoJSON Polygon requires closed rings with four or more positions",
                    ));
                }
                Ok(())
            }),
        MultiPoint | MultiLineString | MultiPolygon | GeometryCollection => {
            let collection = geometry.geometry_type() == GeometryCollection;
            geometry
                .geometries()
                .expect("nested geometry")
                .try_for_each(|child| {
                    if !collection && child.is_empty() {
                        return Err(Error::InvalidInput(
                            "GeoJSON Multi geometry cannot contain an empty component",
                        ));
                    }
                    check_geojson(child)
                })
        }
        _ => Err(Error::Unsupported(
            "geometry type has no GeoJSON representation",
        )),
    }
}

impl Serialize for GeoJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let geometry = self.0;
        let mut output = serializer.serialize_struct("GeoJson", 2)?;
        output.serialize_field("type", &geometry.geometry_type())?;
        if geometry.geometry_type() == GeometryType::GeometryCollection {
            struct Collection<'row>(Geometries<'row>);

            impl Serialize for Collection<'_> {
                fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                    serializer.collect_seq(self.0.clone().map(GeoJson))
                }
            }

            output.serialize_field(
                "geometries",
                &Collection(geometry.geometries().expect("geometry collection")),
            )?;
        } else {
            output.serialize_field("coordinates", &GeoJsonCoordinates(geometry))?;
        }
        output.end()
    }
}

struct GeoJsonCoordinates<'row>(GeometryRef<'row>);

impl Serialize for GeoJsonCoordinates<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let geometry = self.0;
        match geometry.geometry_type().layout() {
            Layout::Point => PointCoordinates(geometry.point()).serialize(serializer),
            Layout::Coordinates => geometry
                .coordinates()
                .expect("coordinate geometry")
                .serialize(serializer),
            Layout::Rings => geometry
                .rings()
                .expect("ring geometry")
                .serialize(serializer),
            Layout::NurbsCurve => unreachable!("NURBS curves cannot be projected as GeoJSON"),
            Layout::Geometries => serializer.collect_seq(
                geometry
                    .geometries()
                    .expect("nested geometry")
                    .map(GeoJsonCoordinates),
            ),
        }
    }
}
