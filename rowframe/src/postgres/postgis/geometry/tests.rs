use std::fmt::Write;

use super::*;
use crate::postgres::param::Parameters;

fn ewkb(code: u32, srid: Option<i32>) -> Vec<u8> {
    let mut bytes = vec![1];
    let code = if srid.is_some() {
        code | SRID_FLAG
    } else {
        code
    };
    bytes.extend_from_slice(&code.to_le_bytes());
    if let Some(srid) = srid {
        bytes.extend_from_slice(&srid.to_le_bytes());
    }
    bytes
}

fn aggregate(code: u32, srid: Option<i32>, children: &[&[u8]]) -> Vec<u8> {
    let mut bytes = ewkb(code, srid);
    bytes.extend_from_slice(&u32::try_from(children.len()).unwrap().to_le_bytes());
    for child in children {
        bytes.extend_from_slice(child);
    }
    bytes
}

fn positions(positions: &[[f64; 2]]) -> Vec<u8> {
    let mut bytes = u32::try_from(positions.len())
        .unwrap()
        .to_le_bytes()
        .to_vec();
    bytes.extend(
        positions
            .iter()
            .flat_map(|p| p.iter().flat_map(|n| n.to_le_bytes())),
    );
    bytes
}

fn nurbs_curve() -> Vec<u8> {
    let mut bytes = ewkb(1021, Some(4326));
    bytes.extend_from_slice(&1_u32.to_le_bytes()); // Degree.
    bytes.extend_from_slice(&2_u32.to_le_bytes()); // Control point count.
    bytes.push(1);
    bytes.extend([1.0_f64, 2.0, 3.0].into_iter().flat_map(f64::to_le_bytes));
    bytes.push(0); // Default weight.
    bytes.push(0);
    bytes.extend([4.0_f64, 5.0, 6.0].into_iter().flat_map(f64::to_be_bytes));
    bytes.push(1);
    bytes.extend_from_slice(&0.5_f64.to_be_bytes());
    bytes.extend_from_slice(&4_u32.to_le_bytes());
    bytes.extend(
        [0.0_f64, 0.0, 1.0, 1.0]
            .into_iter()
            .flat_map(f64::to_le_bytes),
    );
    bytes
}

#[test]
fn geometry_and_geography_borrow_their_field_and_bind_binary() {
    let coordinate = Coordinate {
        x: 174.75,
        y: -36.85,
        z: Some(15.25),
        m: Some(-10.5),
    };
    let owned = Geometry::point(coordinate, Some(4326));
    let binary = owned.as_ewkb();
    assert_eq!(&binary[..9], &[1, 1, 0, 0, 0xe0, 0xe6, 0x10, 0, 0]);
    let field = Field::new(Some(binary), FieldFormat::Binary);
    let geometry = GeometryRef::from_sql(field).unwrap();
    let geography = GeographyRef::from_sql(field).unwrap();
    assert_eq!(geometry.as_ewkb().unwrap().as_ptr(), binary.as_ptr());
    assert_eq!(geography.as_ewkb().unwrap().as_ptr(), binary.as_ptr());
    assert_eq!(geometry.srid(), Some(4326));
    assert_eq!(geometry.dimensions(), Dimensions::Xyzm);
    assert_eq!(geometry.point(), Some(coordinate));
    assert_eq!(
        PointRef::from_sql(field).unwrap().coordinate(),
        Some(coordinate)
    );
    assert!(LineStringRef::from_sql(field).is_err());
    assert_eq!(geography.point(), Some(coordinate));
    assert_eq!(Geography::from_sql(field).unwrap().as_ewkb(), binary);

    let mut hex = String::from("\\x");
    for byte in binary {
        write!(hex, "{byte:02x}").unwrap();
    }
    let field = Field::new(Some(hex.as_bytes()), FieldFormat::Text);
    let text = GeographyRef::from_sql(field).unwrap();
    assert_eq!(text.as_hex_ewkb().unwrap().as_ptr(), hex[2..].as_ptr());
    assert_eq!(text.point(), Some(coordinate));
    assert_eq!(text.try_to_owned().unwrap().as_ewkb(), binary);
    assert_eq!(text.to_string(), hex[2..].to_uppercase());

    let oid = ParamType::from_code(42_000);
    let mut buffer = Vec::new();
    let input: [&dyn ToSql; 3] = [&owned, &geometry, &text];
    let params = Parameters::new(&input, Some(&[oid; 3]), &mut buffer).unwrap();
    for param in params.as_slice() {
        assert_eq!(param.ty, oid);
        assert_eq!(param.format, FieldFormat::Binary);
        assert_eq!(param.bytes(&buffer), Some(binary));
    }

    let mut point_buffer = Vec::new();
    for (coordinate, srid) in [(coordinate, Some(4326)), (Coordinate::xy(3.0, 5.0), None)] {
        point_buffer.clear();
        let encoded = coordinate
            .encode_point(srid, &mut ParameterBuffer::new(&mut point_buffer))
            .unwrap();
        assert_eq!(encoded.ty, ParamType::Infer);
        assert_eq!(encoded.format, FieldFormat::Binary);
        assert_eq!(point_buffer, Geometry::point(coordinate, srid).as_ewkb());
    }

    let null = Field::new(None, FieldFormat::Binary);
    assert!(matches!(GeometryRef::from_sql(null), Err(Error::NullField)));
    assert!(
        Option::<GeographyRef<'_>>::from_sql(null)
            .unwrap()
            .is_none()
    );
}

#[test]
fn nested_shapes_inherit_srid_with_per_shape_byte_order_and_dimensions() {
    // XDR ISO WKB Point M(1 2 17), nested in NDR EWKB with an SRID.
    let xym = [
        0, 0, 0, 7, 0xd1, 0x3f, 0xf0, 0, 0, 0, 0, 0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x31, 0,
        0, 0, 0, 0, 0,
    ];
    let xyz = Geometry::point(
        Coordinate {
            x: 3.0,
            y: 4.0,
            z: Some(10.0),
            m: None,
        },
        None,
    );
    let collection = aggregate(7, Some(2193), &[&xym, xyz.as_ewkb()]);

    let root = GeometryRef::from_ewkb(&collection).unwrap();
    let GeometryShape::GeometryCollection(collection_view) = root.shape() else {
        panic!("expected a geometry collection");
    };
    let mut children = collection_view.geometries();
    assert_eq!(children.len(), 2);
    let child = children.next().unwrap();
    assert_eq!(child.as_ewkb().unwrap(), xym);
    assert_eq!(child.srid(), Some(2193));
    assert_eq!(child.dimensions(), Dimensions::Xym);
    assert_eq!(child.point().unwrap().m, Some(17.0));
    let child_owned = child.try_to_owned().unwrap();
    assert_eq!(
        &child_owned.as_ewkb()[..9],
        &[0, 0x20, 0, 7, 0xd1, 0, 0, 8, 0x91]
    );
    assert_eq!(
        GeometryRef::from_ewkb(child_owned.as_ewkb())
            .unwrap()
            .point(),
        child.point()
    );
    assert_eq!(children.next().unwrap().point().unwrap().z, Some(10.0));
    assert!(children.next().is_none());
}

#[test]
fn curved_and_surface_geometries_keep_their_structure() {
    let ring = positions(&[[0.0, 0.0], [2.0, 0.0], [0.0, 2.0], [0.0, 0.0]]);
    let mut arc = ewkb(8, None);
    arc.extend(positions(&[[0.0, 0.0], [2.0, 0.0], [0.0, 0.0]]));
    let curve = aggregate(9, None, &[&arc]);
    let curve_polygon = aggregate(10, None, &[&curve]);
    let surface = aggregate(12, Some(4326), &[&curve_polygon]);
    let geometry = GeometryRef::from_ewkb(&surface).unwrap();
    let polygon = geometry.geometries().unwrap().next().unwrap();
    let GeometryShape::CurvePolygon(polygon) = polygon.shape() else {
        panic!("expected a curve polygon");
    };
    let curve = polygon.rings().next().unwrap();
    let arc = curve.geometries().unwrap().next().unwrap();
    assert_eq!(arc.geometry_type(), GeometryType::CircularString);
    assert_eq!(
        arc.coordinates().unwrap().nth(1),
        Some(Coordinate::xy(2.0, 0.0))
    );
    assert_eq!(arc.srid(), Some(4326));

    let triangle = aggregate(17, None, &[&ring]);
    let tin = aggregate(16, Some(4326), &[&triangle]);
    let geometry = GeometryRef::from_ewkb(&tin).unwrap();
    let triangle = geometry.geometries().unwrap().next().unwrap();
    assert_eq!(triangle.geometry_type(), GeometryType::Triangle);
    assert_eq!(triangle.rings().unwrap().next().unwrap().len(), 4);
    assert_eq!(triangle.srid(), Some(4326));

    let polygon = aggregate(3, None, &[&ring]);
    let polyhedral = aggregate(15, None, &[&polygon]);
    let geometry = GeometryRef::from_ewkb(&polyhedral).unwrap();
    assert_eq!(
        geometry
            .geometries()
            .unwrap()
            .next()
            .unwrap()
            .geometry_type(),
        GeometryType::Polygon
    );
}

#[test]
fn reads_nurbs_metadata_and_mixed_endian_control_points() {
    let bytes = nurbs_curve();
    let geometry = GeometryRef::from_ewkb(&bytes).unwrap();
    let GeometryShape::NurbsCurve(curve) = geometry.shape() else {
        panic!("expected a NURBS curve");
    };
    assert_eq!(geometry.srid(), Some(4326));
    assert_eq!(geometry.dimensions(), Dimensions::Xyz);
    assert_eq!(curve.degree(), 1);
    let mut points = curve.control_points();
    assert_eq!(points.len(), 2);
    let first = points.next().unwrap();
    assert_eq!(
        first.coordinate,
        Coordinate {
            x: 1.0,
            y: 2.0,
            z: Some(3.0),
            m: None
        }
    );
    assert_eq!(first.weight, None);
    let second = points.next().unwrap();
    assert_eq!(
        second.coordinate,
        Coordinate {
            x: 4.0,
            y: 5.0,
            z: Some(6.0),
            m: None
        }
    );
    assert_eq!(second.weight, Some(0.5));
    assert_eq!(curve.knots().collect::<Vec<_>>(), [0.0, 0.0, 1.0, 1.0]);
    assert!(GeometryRef::from_ewkb(&bytes[..bytes.len() - 1]).is_err());
}

#[test]
fn accepts_nurbs_ewkb_emitted_by_postgis_3_7() {
    // ST_AsEWKB of a degree-one XYZ curve with weights 1 and 0.5.
    let ndr = concat!(
        "01fd030020e6100000010000000200000001000000000000f03f0000000000000040",
        "0000000000000840000100000000000010400000000000001440000000000000184001",
        "000000000000e03f0400000000000000000000000000000000000000000000000000f03f",
        "000000000000f03f",
    );
    let xdr = concat!(
        "00200003fd000010e60000000100000002003ff00000000000004000000000000000",
        "4008000000000000000040100000000000004014000000000000401800000000000001",
        "3fe000000000000000000004000000000000000000000000000000003ff0000000000000",
        "3ff0000000000000",
    );

    for hex in [ndr, xdr] {
        let geometry = GeometryRef::from_hex_ewkb(hex).unwrap();
        let GeometryShape::NurbsCurve(curve) = geometry.shape() else {
            panic!("expected a NURBS curve");
        };
        assert_eq!(curve.degree(), 1);
        assert_eq!(curve.control_points().nth(1).unwrap().weight, Some(0.5));
        assert_eq!(curve.knots().collect::<Vec<_>>(), [0.0, 0.0, 1.0, 1.0]);
    }

    let empty = GeometryRef::from_hex_ewkb("01fd030020e6100000010000000000000000000000").unwrap();
    assert_eq!(empty.geometry_type(), GeometryType::NurbsCurve);
    assert!(empty.is_empty());
}

#[test]
fn empty_shapes_and_bad_encodings_are_distinct() {
    let empty = Geometry::point(Coordinate::xy(f64::NAN, f64::NAN), None);
    let empty = empty.as_ref();
    assert!(empty.is_empty());
    assert_eq!(empty.point(), None);
    assert_eq!(empty.coordinates().unwrap().len(), 0);

    let signed_zero = Geometry::point(Coordinate::xy(-0.0, 0.0), None);
    let position = GeometryRef::from_ewkb(signed_zero.as_ewkb())
        .unwrap()
        .point()
        .unwrap();
    assert!(position.x.is_sign_negative());
    assert!(position.y.is_sign_positive());

    for code in 2..=17 {
        let bytes = aggregate(code | M_FLAG, Some(4326), &[]);
        let empty = GeometryRef::from_ewkb(&bytes).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.dimensions(), Dimensions::Xym);
        assert_eq!(empty.srid(), Some(4326));
    }

    let empty_child = aggregate(4, None, &[empty.as_ewkb().unwrap()]);
    assert!(GeometryRef::from_ewkb(&empty_child).unwrap().is_empty());
    let invalid_child = aggregate(5, None, &[empty.as_ewkb().unwrap()]);
    assert!(GeometryRef::from_ewkb(&invalid_child).is_err());
    let mut wrong_count = ewkb(2, None);
    wrong_count.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(GeometryRef::from_ewkb(&wrong_count).is_err());
    let mut trailing = empty.as_ewkb().unwrap().to_vec();
    trailing.push(0);
    assert!(GeometryRef::from_ewkb(&trailing).is_err());
    assert!(GeometryRef::from_hex_ewkb("015").is_err());
    assert!(GeometryRef::from_hex_ewkb("01010000000000000000000000000000000000000q").is_err());

    let mut deep = Vec::new();
    for _ in 0..MAX_DEPTH {
        deep.extend_from_slice(&[1, 7, 0, 0, 0, 1, 0, 0, 0]);
    }
    deep.extend_from_slice(empty.as_ewkb().unwrap());
    assert!(GeometryRef::from_ewkb(&deep).is_err());
}

#[cfg(all(feature = "serde", feature = "json"))]
#[test]
fn serde_preserves_spatial_details_and_geojson_requires_an_explicit_check() {
    use serde_json::{json, to_value};

    let xyz = Geometry::point(
        Coordinate {
            x: 3.0,
            y: 4.0,
            z: Some(10.0),
            m: None,
        },
        Some(4326),
    );
    let m = Geometry::point(
        Coordinate {
            x: 3.0,
            y: 4.0,
            z: None,
            m: Some(10.0),
        },
        Some(4326),
    );
    let empty = Geometry::point(Coordinate::xy(f64::NAN, f64::NAN), Some(4326));
    let infinity = Geometry::point(Coordinate::xy(0.0, f64::INFINITY), Some(4326));
    assert_eq!(
        to_value(&m).unwrap(),
        json!({
            "type": "Point", "srid": 4326, "dimensions": "XYM", "empty": false, "coordinates": [3.0, 4.0, 10.0]
        })
    );
    assert_eq!(
        to_value(&empty).unwrap(),
        json!({
            "type": "Point", "srid": 4326, "dimensions": "XY", "empty": true, "coordinates": []
        })
    );
    assert_eq!(
        to_value(&infinity).unwrap()["coordinates"],
        json!([0.0, "Infinity"])
    );
    assert_eq!(
        to_value(xyz.as_geojson().unwrap()).unwrap(),
        json!({
            "type": "Point", "coordinates": [3.0, 4.0, 10.0]
        })
    );
    assert!(m.as_geojson().is_err());
    assert!(infinity.as_geojson().is_err());
    assert!(
        Geometry::point(Coordinate::xy(3.0, 4.0), None)
            .as_geojson()
            .is_err()
    );

    let child = Geometry::point(Coordinate::xy(3.0, 4.0), None);
    let multi = aggregate(4, Some(4326), &[child.as_ewkb()]);
    let multi = GeometryRef::from_ewkb(&multi).unwrap();
    assert_eq!(to_value(multi).unwrap()["geometries"][0]["srid"], 4326);
    assert_eq!(
        to_value(multi.as_geojson().unwrap()).unwrap(),
        json!({
            "type": "MultiPoint", "coordinates": [[3.0, 4.0]]
        })
    );

    let curve = nurbs_curve();
    let curve = GeometryRef::from_ewkb(&curve).unwrap();
    assert_eq!(
        to_value(curve).unwrap(),
        json!({
            "type": "NURBSCurve", "srid": 4326, "dimensions": "XYZ", "empty": false,
            "degree": 1, "control_points": [
                {"coordinate": [1.0, 2.0, 3.0], "weight": null},
                {"coordinate": [4.0, 5.0, 6.0], "weight": 0.5}
            ], "knots": [0.0, 0.0, 1.0, 1.0]
        })
    );
    assert!(curve.as_geojson().is_err());
}
