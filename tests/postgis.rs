#![cfg(feature = "postgres-postgis")]

use std::{env, ops::Range};

#[cfg(feature = "postgres-array")]
use rowframe::postgres::PgArray;
#[cfg(feature = "postgres-postgis-raster")]
use rowframe::postgres::postgis::RasterRef;
use rowframe::postgres::postgis::{Box2d, GeographyRef, Geometry, GeometryRef};
use rowframe::postgres::{
    AsyncPostgresConnection, BufferPool, PooledPostgresConnection, PostgresCredentials,
};
use rowframe::{FieldFormat, FromSql};
use rowframe_query::query_row;
use tokio::{net::TcpStream, runtime};

#[query_row(
    schema = "tests/fixtures/postgis_schema.sql",
    queries(
        by_id(id: i32) = "SELECT id, geom, geog FROM public.spatial_sample WHERE id = $1",
        all = "SELECT id, geom, geog FROM public.spatial_sample ORDER BY id",
    ),
)]
struct SpatialSample;

#[query_row(
    schema = "tests/fixtures/postgis_schema.sql",
    queries(
        echo(geom: Option<&GeometryRef<'_>>, geog: Option<&GeographyRef<'_>>) =
            "SELECT $1::spatial.geometry AS geom, $2::spatial.geography AS geog LIMIT 1",
    ),
)]
struct SpatialBindings;

struct SpatialArguments<'row> {
    geom: Geometry,
    geog: GeographyRef<'row>,
}

#[query_row(
    schema = "tests/fixtures/postgis_schema.sql",
    queries(
        echo(values: &SpatialArguments<'_>) = "SELECT
            :geom::spatial.geometry(LineStringZM,4326) AS geom,
            :geog::spatial.geography(Point,4326) AS geog LIMIT 1",
    ),
)]
struct NamedSpatialBindings;

#[test]
#[ignore = "requires the PostGIS test database; see tests/run-postgis.sh"]
fn postgres_generated_named_spatial_bindings_preserve_typmods() {
    test_runtime().block_on(async {
        let mut input_buffer = Vec::new();
        let mut input_db = connect(&mut input_buffer).await;
        let mut output_buffer = Vec::new();
        let mut output_db = connect(&mut output_buffer).await;
        let source = SpatialSample::by_id(&mut input_db, 1)
            .await
            .unwrap()
            .unwrap();
        let row = source.project().unwrap();
        let values = SpatialArguments {
            geom: row.geom.try_to_owned().unwrap(),
            geog: row.geog.unwrap(),
        };
        let echoed = NamedSpatialBindings::echo(&mut output_db, &values)
            .await
            .unwrap()
            .unwrap();
        let row = echoed.project().unwrap();
        assert_eq!(row.geom.unwrap().as_ewkb().unwrap(), values.geom.as_ewkb());
        assert_eq!(row.geog.unwrap().as_ewkb(), values.geog.as_ewkb());
    });
}

#[test]
#[ignore = "requires the PostGIS test database; see tests/run-postgis.sh"]
fn postgres_generated_spatial_rows_borrow_and_bind() {
    test_runtime().block_on(async {
        let (mut input_buffer, storage) = receive_buffer();
        let mut input_db = connect(&mut input_buffer).await;
        let mut output_buffer = Vec::new();
        let mut output_db = connect(&mut output_buffer).await;

        let single = SpatialSample::by_id(&mut input_db, 1).await.unwrap();
        let row = single.as_ref().unwrap().project().unwrap();
        let geometry: GeometryRef<'_> = row.geom;
        let geography: GeographyRef<'_> = row.geog.unwrap();
        assert_in_buffer(&storage, geometry.as_ewkb().unwrap());
        assert_in_buffer(&storage, geography.as_ewkb().unwrap());
        assert_eq!(geometry.srid(), Some(4326));
        assert_eq!(geography.srid(), Some(4326));
        let point = geography.point().unwrap();
        assert_eq!((point.x, point.y), (174.75, -36.875));

        let echoed = SpatialBindings::echo(&mut output_db, Some(&geometry), Some(&geography))
            .await
            .unwrap()
            .unwrap();
        let echoed_row = echoed.project().unwrap();
        assert_eq!(echoed_row.geom.unwrap().as_ewkb(), geometry.as_ewkb());
        assert_eq!(echoed_row.geog.unwrap().as_ewkb(), geography.as_ewkb());
        {
            let echoed_nulls = SpatialBindings::echo(&mut output_db, None, None)
                .await
                .unwrap()
                .unwrap();
            let row = echoed_nulls.project().unwrap();
            assert!(row.geom.is_none() && row.geog.is_none());
        }

        #[cfg(feature = "serde")]
        assert_eq!(serde_json::to_value(single).unwrap(), first_sample_json());

        let many = SpatialSample::all(&mut input_db).await.unwrap();
        let mut rows = many.rows();
        let first = rows.next().unwrap().unwrap();
        assert_in_buffer(&storage, first.geom.as_ewkb().unwrap());
        assert_in_buffer(&storage, first.geog.unwrap().as_ewkb().unwrap());
        let second = rows.next().unwrap().unwrap();
        assert_eq!(second.id, 2);
        assert!(second.geom.is_empty() && second.geog.is_none());
        assert!(rows.next().is_none());

        #[cfg(feature = "serde")]
        {
            let mut json = Vec::new();
            serde_json::to_writer(&mut json, &many).unwrap();
            let samples: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(samples[0], first_sample_json());
            assert_eq!(samples[1]["geom"]["empty"], true);
            assert_eq!(samples[1]["geog"], serde_json::Value::Null);

            let missing = SpatialSample::by_id(&mut input_db, 0).await.unwrap();
            assert_eq!(serde_json::to_string(&missing).unwrap(), "null");
        }
    });
}

#[test]
#[ignore = "requires the PostGIS test database; see tests/run-postgis.sh"]
fn postgres_decodes_server_ewkb_in_both_byte_orders() {
    test_runtime().block_on(async {
        let (mut buffer, storage) = receive_buffer();
        let mut db = connect(&mut buffer).await;
        let response = db
            .query(
                "SELECT spatial.ST_AsEWKB(geom, 'NDR'), spatial.ST_AsEWKB(geom, 'XDR'),
                        spatial.ST_AsEWKB(geog::spatial.geometry, 'NDR'),
                        spatial.ST_AsEWKB(geog::spatial.geometry, 'XDR')
                 FROM public.spatial_sample WHERE id = 1",
                &[],
            )
            .await
            .unwrap();
        let mut fields = response.rows().next().unwrap().fields();
        let geometry_little = GeometryRef::from_sql(fields.next().unwrap().unwrap()).unwrap();
        let geometry_big = GeometryRef::from_sql(fields.next().unwrap().unwrap()).unwrap();
        let geography_little = GeographyRef::from_sql(fields.next().unwrap().unwrap()).unwrap();
        let geography_big = GeographyRef::from_sql(fields.next().unwrap().unwrap()).unwrap();

        for (geometry, byte_order) in [(geometry_little, 1), (geometry_big, 0)] {
            let bytes = geometry.as_ewkb().unwrap();
            assert_in_buffer(&storage, bytes);
            assert_eq!(bytes[0], byte_order);
            assert_eq!(geometry.srid(), Some(4326));
        }
        for (geography, byte_order) in [(geography_little, 1), (geography_big, 0)] {
            let bytes = geography.as_ewkb().unwrap();
            assert_in_buffer(&storage, bytes);
            assert_eq!(bytes[0], byte_order);
            let point = geography.point().unwrap();
            assert_eq!((point.x, point.y), (174.75, -36.875));
        }

        #[cfg(feature = "serde")]
        {
            assert_eq!(
                serde_json::to_value(geometry_little).unwrap(),
                serde_json::to_value(geometry_big).unwrap(),
            );
            assert_eq!(
                serde_json::to_value(geography_little).unwrap(),
                serde_json::to_value(geography_big).unwrap(),
            );
        }
    });
}

#[query_row(
    schema = "tests/fixtures/postgis_schema.sql",
    queries(
        all = "SELECT geom, envelope2, envelope3, dump FROM public.spatial_aux_sample ORDER BY id",
        scan -> batches = "SELECT geom, envelope2, envelope3, dump FROM public.spatial_aux_sample ORDER BY id",
    )
)]
struct SpatialAuxSample;

#[query_row(
    schema = "tests/fixtures/postgis_schema.sql",
    queries(
        echo(envelope: Option<&Box2d>) = "SELECT $1::spatial.box2d AS envelope LIMIT 1",
    ),
)]
struct BoxBindings;

#[test]
#[ignore = "requires the PostGIS test database; see tests/run-postgis.sh"]
fn postgres_generated_mixed_spatial_formats_are_cached() {
    test_runtime().block_on(async {
        let (mut buffer, storage) = receive_buffer();
        let mut db = connect(&mut buffer).await;

        for _ in 0..2 {
            let response = SpatialAuxSample::all(&mut db).await.unwrap();
            let row = response.rows().next().unwrap().unwrap();
            assert_in_buffer(&storage, row.geom.as_ewkb().unwrap());
            assert!(row.dump.path.iter().eq([2, 1]));
            assert_in_buffer(&storage, row.dump.geom.as_ewkb().unwrap());

            #[cfg(feature = "serde")]
            {
                let geom = &first_sample_json()["geom"];
                assert_eq!(
                    serde_json::to_value(&response).unwrap(),
                    serde_json::json!([{
                        "geom": geom,
                        "envelope2": {"xmin": 1.0, "ymin": 2.0, "xmax": 5.0, "ymax": 6.0},
                        "envelope3": {"xmin": 1.0, "ymin": 2.0, "zmin": 3.0,
                                      "xmax": 5.0, "ymax": 6.0, "zmax": 7.0},
                        "dump": {"path": [2, 1], "geom": geom},
                    }]),
                );
            }

            let inner = response.into_inner();
            let mut fields = inner.rows().next().unwrap().fields();
            assert_eq!(
                fields.next().unwrap().unwrap().format(),
                FieldFormat::Binary
            );
            assert_eq!(fields.next().unwrap().unwrap().format(), FieldFormat::Text);
            assert_eq!(fields.next().unwrap().unwrap().format(), FieldFormat::Text);
            assert_eq!(
                fields.next().unwrap().unwrap().format(),
                FieldFormat::Binary
            );
        }

        let envelope = Box2d::new(1.0, 2.0, 5.0, 6.0);
        {
            let mut reader = SpatialAuxSample::scan(&mut db, std::num::NonZeroU32::MIN)
                .await
                .unwrap();
            let batch = reader.next_batch().await.unwrap().unwrap();
            let row = batch.rows().next().unwrap().unwrap();
            assert_in_buffer(&storage, row.geom.as_ewkb().unwrap());
            assert_eq!(row.envelope2, envelope);
            assert!(row.dump.path.iter().eq([2, 1]));
            assert!(reader.next_batch().await.unwrap().is_none());
        }
        for expected in [Some(&envelope), None] {
            let result = BoxBindings::echo(&mut db, expected).await.unwrap().unwrap();
            assert_eq!(result.envelope.as_ref(), expected);
        }
    });
}

#[test]
#[ignore = "requires the PostGIS test database; see tests/run-postgis.sh"]
fn postgres_retained_pooled_spatial_response_keeps_its_wire_formats() {
    test_runtime().block_on(async {
        let (address, password) = test_postgres_settings();
        let mut db = PooledPostgresConnection::connect_tcp(
            address.as_str(),
            test_postgres_credentials(password.as_deref()),
            BufferPool::new(2, 8192),
        )
        .await
        .unwrap();
        let _ = db.query("SET search_path = pg_catalog", &[]).await.unwrap();

        let retained = SpatialAuxSample::all(&mut db).await.unwrap();
        let next = SpatialSample::by_id(&mut db, 2).await.unwrap().unwrap();
        assert!(next.project().unwrap().geom.is_empty());
        drop(db);

        let row = retained.rows().next().unwrap().unwrap();
        assert_eq!(row.envelope2, Box2d::new(1.0, 2.0, 5.0, 6.0));
        let geometry_storage = row.geom.as_ewkb().unwrap().as_ptr();

        #[cfg(feature = "serde")]
        assert_eq!(
            serde_json::to_value(&retained).unwrap()[0]["geom"],
            first_sample_json()["geom"],
        );

        let response = retained.into_inner();
        let mut fields = response.rows().next().unwrap().fields();
        let geometry = fields.next().unwrap().unwrap();
        assert_eq!(geometry.format(), FieldFormat::Binary);
        assert_eq!(geometry.as_bytes().unwrap().as_ptr(), geometry_storage);
        assert_eq!(fields.next().unwrap().unwrap().format(), FieldFormat::Text);
    });
}

#[cfg(feature = "postgres-array")]
#[query_row(
    schema = "tests/fixtures/postgis_schema.sql",
    queries(
        echo(geom: &PgArray<Option<GeometryRef<'_>>>, geog: Option<&PgArray<Option<GeographyRef<'_>>>>) =
            "SELECT $1::spatial.geometry[] AS geom, $2::spatial.geography[] AS geog LIMIT 1",
    ),
)]
struct SpatialArrayBindings;

#[cfg(feature = "postgres-array")]
#[test]
#[ignore = "requires the PostGIS test database; see tests/run-postgis.sh"]
fn postgres_generated_spatial_arrays_use_runtime_type_oids() {
    test_runtime().block_on(async {
        let mut input_buffer = Vec::new();
        let mut input_db = connect(&mut input_buffer).await;
        let (mut output_buffer, storage) = receive_buffer();
        let mut output_db = connect(&mut output_buffer).await;

        let source = SpatialSample::by_id(&mut input_db, 1)
            .await
            .unwrap()
            .unwrap();
        let row = source.project().unwrap();
        let geometry = PgArray::from(vec![Some(row.geom), None, Some(row.geom)]);
        let geography = PgArray::from(vec![None, row.geog]);
        let result = SpatialArrayBindings::echo(&mut output_db, &geometry, Some(&geography))
            .await
            .unwrap()
            .unwrap();
        let row = result.project().unwrap();
        let geometry = row.geom.unwrap();
        let geography = row.geog.unwrap();
        let [Some(first), None, Some(last)] = geometry.elements() else {
            panic!("expected two geometries and a NULL element");
        };
        let [None, Some(point)] = geography.elements() else {
            panic!("expected a NULL element and a geography");
        };
        assert_in_buffer(&storage, first.as_ewkb().unwrap());
        assert_eq!(first.as_ewkb(), last.as_ewkb());
        assert_in_buffer(&storage, point.as_ewkb().unwrap());

        #[cfg(feature = "serde")]
        {
            let sample = first_sample_json();
            assert_eq!(
                serde_json::to_value(result).unwrap(),
                serde_json::json!({
                    "geom": [sample["geom"], null, sample["geom"]],
                    "geog": [null, sample["geog"]],
                }),
            );
        }

        let empty = PgArray::from(Vec::new());
        let result = SpatialArrayBindings::echo(&mut output_db, &empty, None)
            .await
            .unwrap()
            .unwrap();
        let row = result.project().unwrap();
        assert!(row.geom.unwrap().elements().is_empty());
        assert!(row.geog.is_none());
    });
}

#[cfg(feature = "postgres-postgis-raster")]
#[query_row(
    schema = "tests/fixtures/postgis_raster_schema.sql",
    queries(
        all = "SELECT rast, geom, pixel, add_band, raster_band, reclass, stats, merge
        FROM public.spatial_raster_sample ORDER BY id",
    )
)]
struct SpatialRasterSample;

#[cfg(feature = "postgres-postgis-raster")]
#[query_row(
    schema = "tests/fixtures/postgis_raster_schema.sql",
    queries(
        echo(rast: Option<&RasterRef<'_>>) = "SELECT $1::spatial.raster AS rast LIMIT 1",
    ),
)]
struct RasterBindings;

#[cfg(feature = "postgres-postgis-raster")]
#[test]
#[ignore = "requires the PostGIS Raster test database; see tests/run-postgis.sh"]
fn postgres_generated_raster_and_geometry_use_native_wire_formats() {
    test_runtime().block_on(async {
        let (mut buffer, storage) = receive_buffer();
        let mut db = connect(&mut buffer).await;
        let response = SpatialRasterSample::all(&mut db).await.unwrap();
        let row = response.rows().next().unwrap().unwrap();
        let metadata = row.rast.metadata();
        assert_eq!(
            (metadata.width, metadata.height, metadata.srid),
            (2, 3, 4326)
        );
        assert_eq!(metadata.band_count, 1);
        assert_in_buffer(&storage, row.geom.as_ewkb().unwrap());
        assert_in_buffer(&storage, row.rast.as_hex_wkb().unwrap().as_bytes());
        assert_eq!(row.pixel.val, Some(7.0));
        assert_in_buffer(&storage, row.pixel.geom.unwrap().as_ewkb().unwrap());
        assert_eq!(row.add_band.pixeltype.as_deref(), Some("8BUI"));
        assert_eq!(row.add_band.index, None);
        assert_eq!(row.raster_band.nband, Some(1));
        assert_eq!(row.raster_band.rast.unwrap(), row.rast);
        assert_eq!(
            row.reclass.reclassexpr.as_deref(),
            Some("[0-100]:1,(100-255]:2")
        );
        assert_eq!((row.stats.count, row.stats.sum), (Some(6), Some(42.0)));
        assert_eq!(row.merge.uniontype.as_deref(), Some("LAST"));

        let mut output_buffer = Vec::new();
        let mut output_db = connect(&mut output_buffer).await;
        for expected in [Some(&row.rast), None] {
            let result = RasterBindings::echo(&mut output_db, expected)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.project().unwrap().rast.as_ref(), expected);
        }

        #[cfg(feature = "serde")]
        {
            let json = serde_json::to_value(&response).unwrap();
            assert_eq!(json[0]["rast"]["metadata"]["width"], 2);
            assert_eq!(
                json[0]["rast"]["bands"][0]["pixels"],
                serde_json::to_value([7.0; 6]).unwrap(),
            );
            assert_eq!(json[0]["rast"]["bands"][0]["nodata"], 255.0);
            assert_eq!(json[0]["geom"], first_sample_json()["geom"]);
        }

        let inner = response.into_inner();
        let mut fields = inner.rows().next().unwrap().fields();
        let raster = fields.next().unwrap().unwrap();
        assert_eq!(raster.format(), FieldFormat::Text);
        assert_in_buffer(&storage, raster.as_bytes().unwrap());
        assert_eq!(
            fields.next().unwrap().unwrap().format(),
            FieldFormat::Binary
        );
    });
}

#[cfg(feature = "postgres-postgis-topology")]
#[query_row(
    schema = "tests/fixtures/postgis_topology_schema.sql",
    queries(
        by_id(id: i32) = "SELECT topo, element, elements, face_edge, diagnostic
            FROM public.spatial_topology_sample WHERE id = $1",
    ),
)]
struct SpatialTopologySample;

#[cfg(feature = "postgres-postgis-topology")]
#[test]
#[ignore = "requires the PostGIS Topology test database; see tests/run-postgis.sh"]
fn postgres_generated_topology_uses_native_composite_and_domain_types() {
    test_runtime().block_on(async {
        let (mut buffer, storage) = receive_buffer();
        let mut db = connect(&mut buffer).await;
        let single = SpatialTopologySample::by_id(&mut db, 1).await.unwrap().unwrap();
        let row = single.project().unwrap();
        assert_eq!((row.topo.topology_id, row.topo.layer_id, row.topo.id), (1, 2, 5_000_000_000));
        let elements = row.elements.as_ref().unwrap().as_array();
        assert_eq!(elements.dimensions()[0].lower_bound, 0);
        assert_eq!(elements.dimensions()[1].lower_bound, 1);
        assert_eq!(elements.elements(), &[Some(5_000_000_000), Some(2), Some(-3), Some(4)]);
        assert_eq!(row.face_edge.edge, -5_000_000_000);
        assert_in_buffer(&storage, row.diagnostic.error.as_bytes());

        #[cfg(feature = "serde")]
        assert_eq!(
            serde_json::to_value(single).unwrap(),
            serde_json::json!({
                "topo": {"topology_id": 1, "layer_id": 2, "id": 5_000_000_000_i64, "geometry_type": 3},
                "element": [5_000_000_000_i64, 2],
                "elements": [[5_000_000_000_i64, 2], [-3, 4]],
                "face_edge": {"sequence": 1, "edge": -5_000_000_000_i64},
                "diagnostic": {"error": "Topology diagnostic", "id1": 5_000_000_000_i64, "id2": null},
            }),
        );
    });
}

#[cfg(feature = "serde")]
fn first_sample_json() -> serde_json::Value {
    serde_json::json!({
        "id": 1,
        "geom": {
            "type": "LineString", "srid": 4326, "dimensions": "XYZM", "empty": false,
            "coordinates": [[1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0]],
        },
        "geog": {
            "type": "Point", "srid": 4326, "dimensions": "XY", "empty": false,
            "coordinates": [174.75, -36.875],
        },
    })
}

#[cfg(all(feature = "serde", feature = "chrono", feature = "decimal"))]
#[query_row(
    schema = "tests/fixtures/postgis_schema.sql",
    queries(
        by_id(id: i32) = "SELECT geom, observed_at, cost FROM public.spatial_sample WHERE id = $1",
    ),
)]
struct SpatialScalars;

#[cfg(all(feature = "serde", feature = "chrono", feature = "decimal"))]
#[test]
#[ignore = "requires the PostGIS test database; see tests/run-postgis.sh"]
fn postgres_serializes_spatial_and_existing_scalar_codecs_together() {
    test_runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut db = connect(&mut buffer).await;
        let single = SpatialScalars::by_id(&mut db, 1).await.unwrap();
        assert_eq!(
            serde_json::to_value(single).unwrap(),
            serde_json::json!({
                "geom": first_sample_json()["geom"],
                "observed_at": "2020-01-02T03:04:05.123456Z",
                "cost": "123456.780",
            }),
        );
    });
}

fn test_runtime() -> runtime::Runtime {
    runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn connect(buffer: &mut Vec<u8>) -> AsyncPostgresConnection<'_, TcpStream> {
    let (address, password) = test_postgres_settings();
    let mut db = AsyncPostgresConnection::connect_tcp(
        address.as_str(),
        test_postgres_credentials(password.as_deref()),
        buffer,
    )
    .await
    .unwrap();
    let _ = db.query("SET search_path = pg_catalog", &[]).await.unwrap();
    db
}

fn test_postgres_settings() -> (String, Option<String>) {
    let address = env::var("ROWFRAME_QUERY_TEST_PG_ADDR").expect("set ROWFRAME_QUERY_TEST_PG_ADDR");
    let password = env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok();
    (address, password)
}

fn test_postgres_credentials(password: Option<&str>) -> PostgresCredentials<'_> {
    PostgresCredentials {
        user: "rowframe_query",
        database: "rowframe_query_spatial",
        password: password.map(str::as_bytes),
    }
}

fn receive_buffer() -> (Vec<u8>, Range<usize>) {
    let buffer = Vec::<u8>::with_capacity(8192);
    let start = buffer.as_ptr().addr();
    let storage = start..start + buffer.capacity();
    (buffer, storage)
}

fn assert_in_buffer(storage: &Range<usize>, bytes: &[u8]) {
    let observed = bytes.as_ptr().addr();
    assert!(storage.contains(&observed));
    assert!(observed + bytes.len() <= storage.end);
}
