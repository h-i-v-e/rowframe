use super::*;

fn header(order: ByteOrder, width: u16, height: u16, bands: u16) -> Vec<u8> {
    let mut bytes = vec![match order {
        ByteOrder::Big => 0,
        ByteOrder::Little => 1,
    }];
    bytes.extend_from_slice(&[0; 2]);
    bytes.extend_from_slice(&order.little(bands.to_le_bytes()));
    for value in [0.5_f64, -0.5, 10.0, 20.0, 0.25, -0.25] {
        bytes.extend_from_slice(&order.little(value.to_le_bytes()));
    }
    bytes.extend_from_slice(&order.little(4326_i32.to_le_bytes()));
    bytes.extend_from_slice(&order.little(width.to_le_bytes()));
    bytes.extend_from_slice(&order.little(height.to_le_bytes()));
    bytes
}

fn to_hex(wkb: &[u8]) -> String {
    wkb.iter().map(|byte| format!("{byte:02X}")).collect()
}

#[test]
fn borrows_wkb_and_hex_wkb_in_both_byte_orders() {
    for order in [ByteOrder::Big, ByteOrder::Little] {
        let mut wkb = header(order, 2, 1, 2);
        wkb.push(HAS_NODATA | 5);
        for value in [-7_i16, -3, -7] {
            wkb.extend_from_slice(&order.little(value.to_le_bytes()));
        }
        wkb.push(10);
        for value in [0.0_f32, 1.5, -0.5] {
            wkb.extend_from_slice(&order.little(value.to_le_bytes()));
        }

        let hex = format!("\\x{}", to_hex(&wkb));
        let binary = RasterRef::from_wkb(&wkb).unwrap();
        let text = RasterRef::from_hex_wkb(&hex).unwrap();
        assert_eq!(binary, text);
        assert_eq!(binary.as_wkb().unwrap().as_ptr(), wkb.as_ptr());
        assert_eq!(text.as_hex_wkb().unwrap().as_ptr(), hex[2..].as_ptr(),);
        assert_eq!(text.try_to_owned().unwrap().as_wkb(), wkb);
        assert_eq!(text.metadata().srid, 4326);
        assert_eq!(text.metadata().pixel_to_world(1.0, 2.0), (11.0, 18.75));
        let mut bands = text.bands();
        assert_eq!(bands.len(), 2);
        let band = bands.next().unwrap();
        assert_eq!(band.pixel_type(), RasterPixelType::Int16);
        assert_eq!(band.nodata(), Some(-7.0));
        assert_eq!(band.value(0, 0), Some(-3.0));
        assert_eq!(band.value(1, 0), None);
        assert_eq!(band.pixel(1, 0), Some(-7.0));
        assert_eq!(band.pixel(2, 0), None);
        assert_eq!(band.pixels().unwrap().collect::<Vec<_>>(), [-3.0, -7.0]);
        let band = bands.next().unwrap();
        assert_eq!(band.pixel_type(), RasterPixelType::Float32);
        assert_eq!(band.nodata(), None);
        assert_eq!(band.pixel(0, 0), Some(1.5));
        assert_eq!(band.pixel(1, 0), Some(-0.5));
        assert!(bands.next().is_none());
    }
}

#[test]
fn handles_external_bands_and_subbyte_pixels() {
    let mut wkb = header(ByteOrder::Little, 1, 1, 2);
    wkb.extend_from_slice(&[OFFLINE | HAS_NODATA | IS_NODATA | 4, 255, 7]);
    let path = b"/rasters/tile.tif";
    wkb.extend_from_slice(path);
    wkb.push(0);
    wkb.extend_from_slice(&[2, 0, 15]);

    let binary = RasterRef::from_wkb(&wkb).unwrap();
    let external = binary.band(0).unwrap();
    assert!(external.is_nodata());
    assert_eq!(external.nodata(), Some(255.0));
    assert_eq!(external.pixel(0, 0), None);
    assert!(external.pixels().is_none());
    let external = external.external().unwrap();
    assert_eq!(external.index(), 7);
    assert!(matches!(external.path().unwrap(), Cow::Borrowed(bytes) if bytes == path));

    let hex = to_hex(&wkb);
    let text = RasterRef::from_hex_wkb(&hex).unwrap();
    assert_eq!(
        text.band(0).unwrap().external().unwrap().path().unwrap(),
        path.as_slice()
    );
    let band = text.band(1).unwrap();
    assert_eq!(band.pixel_type(), RasterPixelType::UInt4);
    assert_eq!(band.pixel(0, 0), Some(15.0));
}

#[test]
fn rejects_bad_endianness_version_lengths_and_band_types() {
    let mut wkb = header(ByteOrder::Little, 2, 1, 1);
    wkb.extend_from_slice(&[4, 0, 1, 2]);
    for len in 0..wkb.len() {
        assert!(
            RasterRef::from_wkb(&wkb[..len]).is_err(),
            "prefix length {len}"
        );
    }
    for (index, malformed) in [(0, 3), (1, 1), (3, 2), (57, 3), (61, 0x0f), (61, OFFLINE)] {
        let original = std::mem::replace(&mut wkb[index], malformed);
        assert!(RasterRef::from_wkb(&wkb).is_err(), "offset {index}");
        wkb[index] = original;
    }
    wkb.push(0);
    assert!(RasterRef::from_wkb(&wkb).is_err());
    assert!(RasterRef::from_hex_wkb("012x").is_err());
    assert!(RasterRef::from_hex_wkb("012").is_err());
    let null = Field::new(None, FieldFormat::Text);
    assert_eq!(Option::<RasterRef>::from_sql(null).unwrap(), None);
    assert!(matches!(Raster::from_sql(null), Err(Error::NullField)));
}

#[test]
fn reads_float16_and_non_finite_values() {
    let mut wkb = header(ByteOrder::Big, 4, 1, 1);
    wkb.push(HAS_NODATA | 9);
    for bits in [0x7e00_u16, 0x7e01, 0x0001, 0x3e00, 0xfc00] {
        wkb.extend_from_slice(&bits.to_be_bytes());
    }
    let view = RasterRef::from_wkb(&wkb).unwrap();
    let band = view.band(0).unwrap();
    assert_eq!(band.pixel_type(), RasterPixelType::Float16);
    assert!(band.nodata().unwrap().is_nan());
    assert!(band.pixel(0, 0).unwrap().is_nan());
    assert_eq!(band.value(0, 0), None);
    assert_eq!(band.value(1, 0), Some(2.0_f64.powi(-24)));
    assert_eq!(band.value(2, 0), Some(1.5));
    assert_eq!(band.value(3, 0), Some(f64::NEG_INFINITY));
}

#[cfg(all(feature = "serde", feature = "json"))]
#[test]
fn serializes_pixels_and_nodata_from_borrowed_hex_wkb() {
    let mut wkb = header(ByteOrder::Little, 2, 1, 1);
    wkb.push(HAS_NODATA | 11);
    for value in [f64::NAN, f64::INFINITY, 3.5] {
        wkb.extend_from_slice(&value.to_le_bytes());
    }
    let hex = to_hex(&wkb);
    let view = RasterRef::from_hex_wkb(&hex).unwrap();
    let serialized = serde_json::to_value(view).unwrap();
    assert_eq!(serialized["metadata"]["srid"], 4326);
    assert_eq!(
        serialized["bands"][0],
        serde_json::json!({
            "pixel_type": "64BF",
            "nodata": "NaN",
            "is_nodata": false,
            "pixels": ["Infinity", 3.5],
            "external": null,
        })
    );
    assert_eq!(
        serde_json::to_value(view.try_to_owned().unwrap()).unwrap(),
        serialized
    );
}
