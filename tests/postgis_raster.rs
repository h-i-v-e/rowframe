#![cfg(all(feature = "postgres-postgis-raster", feature = "postgres-tcp"))]

use std::env;

use rowframe::postgres::PostgresFormat::{Binary, Text};
use rowframe::postgres::postgis::{
    AddBandArg, GeomVal, RastBandArg, Raster, RasterPixelType, RasterRef, ReclassArg, SummaryStats,
    UnionArg,
};
use rowframe::postgres::{PostgresConnection, PostgresCredentials, PostgresFormats};
use rowframe::{Field, FromSql, Response};

const RASTER: &str =
    "ST_AddBand(ST_MakeEmptyRaster(2,1,10,20,0.5,-0.5,0,0,4326),'16BSI'::text,-3,-7)";

fn fields<'row>(response: &Response<'row>) -> impl Iterator<Item = Field<'row>> + use<'row> {
    response.rows().next().unwrap().fields().map(Result::unwrap)
}

#[test]
#[ignore = "requires PostGIS and postgis_raster on a TCP PostgreSQL server and the ROWFRAME_PG_* test settings"]
fn postgis_raster_native_and_wkb_round_trips() {
    let address = env::var("ROWFRAME_PG_TCP").unwrap();
    let user = env::var("ROWFRAME_PG_USER").unwrap();
    let database = env::var("ROWFRAME_PG_DATABASE").unwrap();
    let password = env::var("ROWFRAME_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: &user,
        database: &database,
        password: password.as_deref().map(str::as_bytes),
    };
    let mut buffer = Vec::new();
    let mut connection =
        PostgresConnection::connect_tcp(address, credentials, &mut buffer).unwrap();

    let (raster, hex_wkb, geom, val, stats) = {
        let response = connection
        .query_raw(
            &format!("SELECT rast, ST_AsBinary(rast), ST_SummaryStats(rast), geomval FROM (SELECT {RASTER} AS rast) s, LATERAL ST_DumpAsPolygons(rast) geomval"),
            &[],
            PostgresFormats::PerColumn(&[Text, Binary, Binary, Binary]),
        )
        .unwrap();
        let mut columns = fields(&response);
        let field = columns.next().unwrap();
        let native = RasterRef::from_sql(field).unwrap();
        assert_eq!(
            native.as_hex_wkb().unwrap().as_bytes().as_ptr(),
            field.as_bytes().unwrap().as_ptr()
        );
        let field = columns.next().unwrap();
        let wkb = RasterRef::from_sql(field).unwrap();
        assert_eq!(
            wkb.as_wkb().unwrap().as_ptr(),
            field.as_bytes().unwrap().as_ptr()
        );
        assert_eq!(native, wkb);
        assert_eq!(native.metadata().srid, 4326);
        assert_eq!((native.metadata().width, native.metadata().height), (2, 1));
        let band = native.band(0).unwrap();
        assert_eq!(band.pixel_type(), RasterPixelType::Int16);
        assert_eq!(band.pixel(0, 0), Some(-3.0));
        assert_eq!(band.nodata(), Some(-7.0));

        let stats = SummaryStats::from_sql(columns.next().unwrap()).unwrap();
        assert_eq!(stats.count, Some(2));
        assert_eq!(stats.sum, Some(-6.0));
        let geomval = GeomVal::from_sql(columns.next().unwrap()).unwrap();
        assert_eq!(geomval.val, Some(-3.0));
        assert_eq!(geomval.geom.unwrap().srid(), Some(4326));

        let raster = native.try_to_owned().unwrap();
        let geom = geomval.geom.unwrap().try_to_owned().unwrap();
        (
            raster,
            native.as_hex_wkb().unwrap().to_owned(),
            geom,
            geomval.val,
            stats,
        )
    };
    let geomval = GeomVal {
        geom: Some(geom.as_ref()),
        val,
    };
    let hex_raster = RasterRef::from_hex_wkb(&hex_wkb).unwrap();
    let band_arg = RastBandArg {
        rast: Some(raster.as_ref()),
        nband: Some(1),
    };
    let add = AddBandArg {
        index: None,
        pixeltype: Some("8BUI".into()),
        initialvalue: Some(7.0),
        nodataval: Some(255.0),
    };
    let reclass = ReclassArg {
        nband: Some(1),
        reclassexpr: Some("[0-10]:1,(10-255]:2".into()),
        pixeltype: Some("8BUI".into()),
        nodataval: None,
    };
    let union_arg = UnionArg {
        nband: Some(1),
        uniontype: Some("SUM".into()),
    };
    {
        let response = connection
        .query_raw(
            "SELECT $1::raster, $2::rastbandarg, $3::addbandarg, $4::reclassarg, $5::summarystats, $6::unionarg, $7::geomval, $8::raster",
            &[&raster, &band_arg, &add, &reclass, &stats, &union_arg, &geomval, &hex_raster],
            PostgresFormats::PerColumn(&[Text, Text, Binary, Text, Binary, Binary, Binary, Text]),
        )
        .unwrap();
        let mut columns = fields(&response);
        assert_eq!(Raster::from_sql(columns.next().unwrap()).unwrap(), raster);
        assert_eq!(
            RastBandArg::from_sql(columns.next().unwrap()).unwrap(),
            band_arg
        );
        assert_eq!(AddBandArg::from_sql(columns.next().unwrap()).unwrap(), add);
        assert_eq!(
            ReclassArg::from_sql(columns.next().unwrap()).unwrap(),
            reclass
        );
        assert_eq!(
            SummaryStats::from_sql(columns.next().unwrap()).unwrap(),
            stats
        );
        assert_eq!(
            UnionArg::from_sql(columns.next().unwrap()).unwrap(),
            union_arg
        );

        assert_eq!(GeomVal::from_sql(columns.next().unwrap()).unwrap(), geomval);
        assert_eq!(
            RasterRef::from_sql(columns.next().unwrap()).unwrap(),
            hex_raster
        );
    }

    {
        let response = connection
            .query_raw("SELECT $1::raster IS NULL", &[&None::<Raster>], Binary)
            .unwrap();
        assert!(bool::from_sql(fields(&response).next().unwrap()).unwrap());
    }

    #[cfg(feature = "postgres-array")]
    assert_add_band_array(&mut connection, add);
}

#[cfg(feature = "postgres-array")]
fn assert_add_band_array(connection: &mut PostgresConnection<'_>, add: AddBandArg) {
    use rowframe::Error;
    use rowframe::postgres::{EncodedParameter, ParamType, ParameterBuffer, PgArray, ToSql, types};

    struct AddBandArray {
        values: PgArray<AddBandArg>,
        array_type: ParamType,
        element_type: ParamType,
    }

    impl ToSql for AddBandArray {
        fn encode<'value>(
            &'value self,
            out: &mut ParameterBuffer<'_>,
        ) -> Result<EncodedParameter<'value>, Error> {
            out.encode_array(&self.values, self.array_type, self.element_type)
        }
    }

    let (array_type, element_type) = {
        let response = connection
            .query_raw(
                "SELECT 'addbandarg[]'::regtype::oid, 'addbandarg'::regtype::oid",
                &[],
                Binary,
            )
            .unwrap();
        let mut columns =
            fields(&response).map(|field| types::from_oid(u32::from_sql(field).unwrap()));
        (columns.next().unwrap(), columns.next().unwrap())
    };

    let values = AddBandArray {
        values: PgArray::from(vec![add]),
        array_type,
        element_type,
    };
    let response = connection
        .query_raw(
            &format!("SELECT ST_AsBinary(ST_AddBand({RASTER}, $1::addbandarg[]))"),
            &[&values],
            Binary,
        )
        .unwrap();
    let raster = RasterRef::from_sql(fields(&response).next().unwrap()).unwrap();
    assert_eq!(raster.metadata().band_count, 2);
    let band = raster.band(1).unwrap();
    assert_eq!(band.pixel_type(), RasterPixelType::UInt8);
    assert_eq!(band.nodata(), Some(255.0));
    assert_eq!(band.pixel(1, 0), Some(7.0));
}
