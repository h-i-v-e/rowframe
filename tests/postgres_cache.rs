use std::{
    env,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};

use rowframe::postgres::{
    AsyncPostgresConnection, BufferPool, EncodedParameter, ParamType, ParameterBuffer,
    PooledPostgresConnection, PostgresCredentials, ToSql,
};
use rowframe::{Error, Field, FromSql, RowSource};
use rowframe_query::query_row;
use tokio::{net::TcpStream, runtime};

const PREPARED_STATS: &str =
    "SELECT COUNT(*), COALESCE(SUM(generic_plans + custom_plans), 0)::BIGINT
    FROM pg_catalog.pg_prepared_statements WHERE statement = $1";
const LOOKUP_SQL: &str = "SELECT $1::BIGINT AS id LIMIT 1";
const INSERT_SQL: &str = "INSERT INTO transaction_account (id, label) VALUES ($1, $2)";
const ECHO_SHADE_SQL: &str = "SELECT $1::rowframe_query_cache_fixture.shade AS shade LIMIT 1";
const INSERT_SHADE_SQL: &str =
    "INSERT INTO rowframe_query_cache_fixture.items (id, shade) VALUES ($1, $2)";
const SHADE_SCHEMA: &str = "rowframe_query_cache_fixture";

#[query_row(
    schema = "tests/fixtures/transaction_schema.sql",
    queries(
        by_id(id: i64) = "SELECT $1::BIGINT AS id LIMIT 1",
        insert(id: i64, label: &str) =
            "INSERT INTO transaction_account (id, label) VALUES ($1, $2)",
    ),
)]
struct CacheItem;

#[derive(Debug, PartialEq, Eq)]
struct Shade<'row>(&'row str);

#[cfg(feature = "serde")]
impl serde::Serialize for Shade<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0)
    }
}

impl<'row> FromSql<'row> for Shade<'row> {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        <&str>::from_sql(field).map(Self)
    }
}

impl ToSql for Shade<'_> {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::text(ParamType::Infer, Some(self.0)))
    }
}

#[query_row(
    schema = "tests/fixtures/postgres_cache_schema.sql",
    types("rowframe_query_cache_fixture.shade" => Shade<'_>),
    queries(
        echo(shade: Shade<'_>) = "SELECT $1::rowframe_query_cache_fixture.shade AS shade LIMIT 1",
        insert(id: i64, shade: Shade<'_>) =
            "INSERT INTO rowframe_query_cache_fixture.items (id, shade) VALUES ($1, $2)",
    ),
)]
struct CacheShade;

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_generated_reads_and_commands_reuse_prepared_statements_until_discard() {
    test_runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut db = connect(&mut buffer).await;
        db.execute(
            "CREATE TEMP TABLE transaction_account (id BIGINT PRIMARY KEY, label TEXT NOT NULL)",
            &[],
        )
        .await
        .unwrap();

        for (id, label) in [(1, "first"), (2, "second")] {
            let row = CacheItem::by_id(&mut db, id).await.unwrap().unwrap();
            assert_eq!(row.id, Some(id));
            assert_eq!(
                CacheItem::insert(&mut db, id, label)
                    .await
                    .unwrap()
                    .rows_affected(),
                1
            );
        }
        for sql in [LOOKUP_SQL, INSERT_SQL] {
            assert_eq!(
                prepared_stats(&db.query(PREPARED_STATS, &[&sql]).await.unwrap()),
                (1, 2)
            );
        }
        let stored = db
            .query("SELECT label FROM transaction_account ORDER BY id", &[])
            .await
            .unwrap();
        let labels = stored
            .rows()
            .map(|row| <&str>::from_sql(row.fields().next().unwrap().unwrap()).unwrap());
        assert!(labels.eq(["first", "second"]));

        db.execute("DISCARD ALL", &[]).await.unwrap();
        assert_eq!(
            prepared_stats(&db.query(PREPARED_STATS, &[&LOOKUP_SQL]).await.unwrap()),
            (0, 0)
        );
        let row = CacheItem::by_id(&mut db, 3).await.unwrap().unwrap();
        assert_eq!(row.id, Some(3));
        assert_eq!(
            prepared_stats(&db.query(PREPARED_STATS, &[&LOOKUP_SQL]).await.unwrap()),
            (1, 1)
        );
    });
}

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_generated_custom_type_cache_tracks_local_rename_and_recreation() {
    with_cache_fixture(assert_custom_type_cache);
}

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_prepared_cache_respects_transaction_local_search_path() {
    const SQL: &str = "SELECT label FROM path_items";

    with_cache_fixture(async |db| {
        for sql in [
            "CREATE TEMP TABLE path_items (label VARCHAR(4) NOT NULL)",
            "INSERT INTO pg_temp.path_items VALUES ('temp')",
            "INSERT INTO rowframe_query_cache_fixture.path_items VALUES ('session')",
            "SET search_path = rowframe_query_cache_fixture, pg_temp, pg_catalog",
        ] {
            db.execute(sql, &[]).await.unwrap();
        }
        assert_eq!(label(&db.query_cached(SQL, &[]).await.unwrap()), "session");

        let mut transaction = db.begin().await.unwrap();
        transaction
            .execute(
                "SET LOCAL search_path = pg_temp, rowframe_query_cache_fixture, pg_catalog",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(
            label(&transaction.query_cached(SQL, &[]).await.unwrap()),
            "temp"
        );
        transaction.commit().await.unwrap();

        assert_eq!(label(&db.query_cached(SQL, &[]).await.unwrap()), "session");
    });
}

fn with_cache_fixture(test: impl AsyncFnOnce(&mut PooledPostgresConnection<TcpStream>)) {
    let runtime = test_runtime();
    let mut fixture = runtime.block_on(async {
        // Hold the fixture lock on a separate connection so a failed test can still clean up.
        let mut fixture = connect_pooled().await;
        let _ = fixture
            .query(
                "SELECT pg_catalog.pg_advisory_lock(7150605169800424330)",
                &[],
            )
            .await
            .unwrap();
        let mut setup = fixture.begin().await.unwrap();
        for sql in include_str!("fixtures/postgres_cache_schema.sql")
            .split_terminator(';')
            .map(str::trim)
            .filter(|sql| !sql.is_empty())
        {
            setup.execute(sql, &[]).await.unwrap();
        }
        setup.commit().await.unwrap();
        fixture
    });

    let result = catch_unwind(AssertUnwindSafe(|| {
        runtime.block_on(async {
            let mut db = connect_pooled().await;
            test(&mut db).await;
        });
    }));
    let cleanup =
        runtime.block_on(fixture.execute("DROP SCHEMA rowframe_query_cache_fixture CASCADE", &[]));
    if let Err(panic) = result {
        resume_unwind(panic);
    }
    cleanup.unwrap();
}

async fn assert_custom_type_cache(db: &mut PooledPostgresConnection<TcpStream>) {
    for (id, shade) in [(1, "red"), (2, "blue")] {
        let row = CacheShade::echo(db, Shade(shade)).await.unwrap().unwrap();
        assert_eq!(row.project().unwrap().shade, Some(Shade(shade)));
        assert_eq!(
            CacheShade::insert(db, id, Shade(shade))
                .await
                .unwrap()
                .rows_affected(),
            1
        );
    }
    for sql in [ECHO_SHADE_SQL, INSERT_SHADE_SQL] {
        assert_eq!(
            prepared_stats(&db.query(PREPARED_STATS, &[&sql]).await.unwrap()),
            (1, 2)
        );
    }
    let original = db.resolve_type_oids(SHADE_SCHEMA, "shade").await.unwrap();

    db.execute(
        "ALTER TYPE rowframe_query_cache_fixture.shade RENAME TO retired_shade",
        &[],
    )
    .await
    .unwrap();
    db.execute(
        "CREATE TYPE rowframe_query_cache_fixture.shade AS ENUM ('green')",
        &[],
    )
    .await
    .unwrap();

    let row = CacheShade::echo(db, Shade("green")).await.unwrap().unwrap();
    assert_eq!(row.project().unwrap().shade, Some(Shade("green")));
    let current = db.resolve_type_oids(SHADE_SCHEMA, "shade").await.unwrap();
    let retired = db
        .resolve_type_oids(SHADE_SCHEMA, "retired_shade")
        .await
        .unwrap();
    assert_eq!(retired, original);
    assert_ne!(current.scalar, original.scalar);
    assert_ne!(current.array.unwrap(), original.array.unwrap());
}

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_type_resolution_tracks_savepoint_rollback() {
    const SCHEMA: &str = "rowframe_query_cache_savepoint";
    const CREATE: &str = "CREATE TYPE rowframe_query_cache_savepoint.shade AS ENUM ('test')";

    test_runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut db = connect(&mut buffer).await;
        let mut transaction = db.begin().await.unwrap();
        transaction
            .execute("CREATE SCHEMA rowframe_query_cache_savepoint", &[])
            .await
            .unwrap();
        transaction.savepoint("before type").await.unwrap();

        transaction.execute(CREATE, &[]).await.unwrap();
        let rolled_back = transaction
            .resolve_type_oids(SCHEMA, "shade")
            .await
            .unwrap();
        transaction.rollback_to("before type").await.unwrap();
        assert!(matches!(
            transaction.resolve_type_oids(SCHEMA, "shade").await,
            Err(Error::InvalidInput(_))
        ));
        transaction.execute(CREATE, &[]).await.unwrap();
        let current = transaction
            .resolve_type_oids(SCHEMA, "shade")
            .await
            .unwrap();
        assert_ne!(current.scalar, rolled_back.scalar);
        assert_ne!(current.array.unwrap(), rolled_back.array.unwrap());

        transaction.rollback().await.unwrap();
        assert!(matches!(
            db.resolve_type_oids(SCHEMA, "shade").await,
            Err(Error::InvalidInput(_))
        ));
    });
}

fn prepared_stats(response: &impl RowSource) -> (i64, i64) {
    let mut rows = response.rows();
    let mut fields = rows
        .next()
        .unwrap()
        .fields()
        .map(|field| i64::from_sql(field.unwrap()).unwrap());
    (fields.next().unwrap(), fields.next().unwrap())
}

fn label(response: &impl RowSource) -> &str {
    let field = response
        .rows()
        .next()
        .unwrap()
        .fields()
        .next()
        .unwrap()
        .unwrap();
    <&str>::from_sql(field).unwrap()
}

async fn connect(buffer: &mut Vec<u8>) -> AsyncPostgresConnection<'_, TcpStream> {
    let (address, password) = postgres_config();
    AsyncPostgresConnection::connect_tcp(address.as_str(), credentials(password.as_deref()), buffer)
        .await
        .unwrap()
}

async fn connect_pooled() -> PooledPostgresConnection<TcpStream> {
    let (address, password) = postgres_config();
    PooledPostgresConnection::connect_tcp(
        address.as_str(),
        credentials(password.as_deref()),
        BufferPool::new(2, 8192),
    )
    .await
    .unwrap()
}

fn postgres_config() -> (String, Option<String>) {
    (
        env::var("ROWFRAME_QUERY_TEST_PG_ADDR").expect("set ROWFRAME_QUERY_TEST_PG_ADDR"),
        env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok(),
    )
}

fn credentials(password: Option<&str>) -> PostgresCredentials<'_> {
    PostgresCredentials {
        user: "rowframe_query",
        database: "rowframe_query",
        password: password.map(str::as_bytes),
    }
}

fn test_runtime() -> runtime::Runtime {
    runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
