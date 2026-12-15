#![cfg(feature = "postgres-postgis")]

use std::env;

use rowframe::postgres::{
    AsyncPostgresConnection, PostgresCredentials,
    postgis::{Coordinate, Geography, GeographyRef},
};
use rowframe_query::query_row;
use tokio::runtime;

#[query_row(
    catalog = "tests/fixtures/geography_catalog.json",
    types("public.geography" => GeographyRef<'row>),
    queries(
        by_slug(slug: &str) = "SELECT location FROM site WHERE slug = $1",
        patch(slug: &str, is_set: bool, location: Option<GeographyRef<'_>>) =
            "UPDATE site SET location = CASE WHEN $2 THEN $3 ELSE location END WHERE slug = $1",
    ),
)]
struct SiteLocation;

#[test]
#[ignore = "requires PostGIS in public at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_catalog_geography_patch() {
    runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let address = env::var("ROWFRAME_QUERY_TEST_PG_ADDR").unwrap();
            let password = env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok();
            let credentials = PostgresCredentials {
                user: "rowframe_query",
                database: "rowframe_query",
                password: password.as_deref().map(str::as_bytes),
            };
            let mut buffer = Vec::new();
            let mut db = AsyncPostgresConnection::connect_tcp(address, credentials, &mut buffer)
                .await
                .unwrap();

            let _ = db.query("BEGIN", &[]).await.unwrap();
            let _ = db
                .query("SET LOCAL search_path = pg_catalog", &[])
                .await
                .unwrap();
            let _ = db
                .query(
                    "CREATE TEMP TABLE site (
                        slug text UNIQUE NOT NULL, location public.geography(Point, 4326)
                    )",
                    &[],
                )
                .await
                .unwrap();
            let slug = "example-site";
            let _ = db
                .query(
                    "INSERT INTO site VALUES (
                        $1, public.ST_SetSRID(public.ST_MakePoint(174.7633, -36.8485), 4326)::public.geography
                    )",
                    &[&slug],
                )
                .await
                .unwrap();

            let initial = Geography::point(Coordinate::xy(174.7633, -36.8485), Some(4326));
            let replacement = Geography::point(Coordinate::xy(174.7756, -41.2866), Some(4326));
            let initial = initial.as_ref();
            let replacement = replacement.as_ref();
            for (is_set, value, expected) in [
                (false, None, Some(initial)),
                (true, Some(replacement), Some(replacement)),
                (true, None, None),
            ] {
                assert_eq!(
                    SiteLocation::patch(&mut db, slug, is_set, value)
                        .await
                        .unwrap()
                        .rows_affected(),
                    1
                );
                let row = SiteLocation::by_slug(&mut db, slug).await.unwrap().unwrap();
                let actual = row.project().unwrap().location;
                let position = |location: GeographyRef<'_>| (location.srid(), location.point());
                assert_eq!(actual.map(position), expected.map(position));
            }
            let _ = db.query("ROLLBACK", &[]).await.unwrap();
        });
}
