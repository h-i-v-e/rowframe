use super::{ByteOrder, Coordinate, Dimensions, FusedIterator, GeometryRef, Source};

/// A NURBS control point and its optional explicit weight.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlPoint {
    /// Position of this control point, including any Z and M ordinates.
    pub coordinate: Coordinate,
    /// In the absence of an explicit weight, the point has weight 1.
    pub weight: Option<f64>,
}

/// A borrowed, exact-size iterator over NURBS control points.
#[derive(Clone, Debug)]
pub struct ControlPoints<'row> {
    source: Source<'row>,
    count: usize,
    dimensions: Dimensions,
}

impl Iterator for ControlPoints<'_> {
    type Item = ControlPoint;

    fn next(&mut self) -> Option<Self::Item> {
        if self.count == 0 {
            return None;
        }
        self.count -= 1;

        let (order, mut coordinate, weight) =
            take_control_point(&mut self.source, self.dimensions).expect("validated control point");
        Some(ControlPoint {
            coordinate: self
                .dimensions
                .read_coordinate(order, &mut coordinate)
                .expect("validated control point coordinate"),
            weight,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.count, Some(self.count))
    }
}

impl ExactSizeIterator for ControlPoints<'_> {}
impl FusedIterator for ControlPoints<'_> {}

/// A borrowed, exact-size iterator over NURBS knots.
#[derive(Clone, Debug)]
pub struct Knots<'row> {
    source: Source<'row>,
    count: usize,
    order: ByteOrder,
}

impl Iterator for Knots<'_> {
    type Item = f64;

    fn next(&mut self) -> Option<Self::Item> {
        if self.count == 0 {
            return None;
        }
        self.count -= 1;
        Some(
            self.order
                .f64(self.source.read().expect("validated curve knot")),
        )
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.count, Some(self.count))
    }
}

impl ExactSizeIterator for Knots<'_> {}
impl FusedIterator for Knots<'_> {}

pub(super) struct NurbsBody<'row> {
    pub(super) degree: u32,
    pub(super) points: ControlPoints<'row>,
    pub(super) knots: Knots<'row>,
}

pub(super) fn view(geometry: GeometryRef<'_>) -> NurbsBody<'_> {
    decode(
        &mut geometry.body(),
        geometry.dimensions(),
        geometry.metadata.order,
    )
    .expect("validated NURBS curve")
}

pub(super) fn decode<'row>(
    source: &mut Source<'row>,
    dimensions: Dimensions,
    order: ByteOrder,
) -> Option<NurbsBody<'row>> {
    // PostGIS 3.7 uses ISO dimension codes and per-control-point endian flags.
    let degree = order.u32(source.read()?);
    if !(1..=10).contains(&degree) {
        return None;
    }
    let count = order.read_count(source)?;
    let points = ControlPoints {
        source: *source,
        count,
        dimensions,
    };
    for _ in 0..count {
        take_control_point(source, dimensions)?;
    }
    let knot_count = order.read_count(source)?;
    let expected = if count == 0 {
        0
    } else {
        count.checked_add(degree as usize + 1)?
    };
    if knot_count != expected {
        return None;
    }
    let knots = Knots {
        source: source.take(knot_count.checked_mul(8)?)?,
        count: knot_count,
        order,
    };
    Some(NurbsBody {
        degree,
        points,
        knots,
    })
}

fn take_control_point<'row>(
    source: &mut Source<'row>,
    dimensions: Dimensions,
) -> Option<(ByteOrder, Source<'row>, Option<f64>)> {
    let order = ByteOrder::read(source)?;
    let coordinate = source.take(dimensions.coordinate_size())?;
    let weight = match source.read::<1>()? {
        [0] => None,
        [1] => Some(order.f64(source.read()?)),
        _ => return None,
    };
    Some((order, coordinate, weight))
}
