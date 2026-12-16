#![cfg(feature = "postgres-tcp")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::env;
use std::ops::Range;

#[cfg(feature = "postgres-tls")]
use rowframe::postgres::PostgresTlsConfig;
#[cfg(feature = "postgres-async")]
use rowframe::postgres::{AsyncPostgresConnection, PostgresListener};
use rowframe::postgres::{
    IsolationLevel, Param, ParamType, PostgresConnection, PostgresCredentials, PostgresError,
    PostgresFormat, PostgresFormats, ToSql, TransactionOptions, types as pg_types,
};
use rowframe::{Connection, Error, Field, Response, RowSource, Statement};
#[cfg(feature = "postgres-async")]
use tokio::io::{AsyncRead, AsyncWrite};

use PostgresFormat::{Binary, Text};

const QUERY: &str = "SELECT $1, $2, $3";
const TYPES: [ParamType; 3] = [pg_types::Numeric, pg_types::Bytea, pg_types::Uuid];
const FORMATS: PostgresFormats<'_> = PostgresFormats::PerColumn(&[Text, Binary, Text]);
const CHECK_TLS: &str =
    "SELECT ssl FROM pg_catalog.pg_stat_ssl WHERE pid = pg_catalog.pg_backend_pid()";
const NULL_UUID: Param<'_> = Param::Null(pg_types::Uuid);
const BATCH_IDS: &str = "SELECT id FROM rowframe_batch_execute ORDER BY id";

thread_local! {
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        // SAFETY: The caller supplies the layout required by GlobalAlloc.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        // SAFETY: The caller supplies the layout required by GlobalAlloc.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation();
        // SAFETY: The caller supplies the live pointer, original layout, and valid new size.
        unsafe { System.realloc(pointer, layout, new_size) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: The caller supplies the live pointer and the original layout.
        unsafe { System.dealloc(pointer, layout) }
    }
}

fn count_allocation() {
    let _ = ALLOCATIONS.try_with(|counter| {
        if let Some(count) = counter.get() {
            counter.set(Some(count.saturating_add(1)));
        }
    });
}

struct AllocationCounter;

impl AllocationCounter {
    fn start() -> Self {
        assert!(ALLOCATIONS.replace(Some(0)).is_none());
        Self
    }

    fn assert_zero(self, description: &str) {
        assert_eq!(ALLOCATIONS.replace(None), Some(0), "{description}");
    }
}

impl Drop for AllocationCounter {
    fn drop(&mut self) {
        ALLOCATIONS.set(None);
    }
}

struct LivePostgres {
    address: String,
    user: String,
    database: String,
    password: String,
}

impl LivePostgres {
    fn from_env() -> Self {
        Self {
            address: env::var("ROWFRAME_PG_TCP").expect("set ROWFRAME_PG_TCP to host:port"),
            user: env::var("ROWFRAME_PG_USER").expect("set ROWFRAME_PG_USER"),
            database: env::var("ROWFRAME_PG_DATABASE").expect("set ROWFRAME_PG_DATABASE"),
            password: env::var("ROWFRAME_PG_PASSWORD")
                .unwrap_or_else(|_| panic!("set ROWFRAME_PG_PASSWORD")),
        }
    }

    fn credentials(&self) -> PostgresCredentials<'_> {
        PostgresCredentials {
            user: &self.user,
            database: &self.database,
            password: Some(self.password.as_bytes()),
        }
    }
}

#[cfg(feature = "postgres-tls")]
struct LiveTls {
    name: String,
    config: PostgresTlsConfig,
    wrong_roots: Option<PostgresTlsConfig>,
}

#[cfg(feature = "postgres-tls")]
impl LiveTls {
    fn from_env() -> Self {
        fn load(path: &std::ffi::OsStr) -> PostgresTlsConfig {
            let pem = std::fs::read(path).expect("read the PEM CA file");
            PostgresTlsConfig::from_pem(&pem).expect("load the PEM CA file")
        }

        let name = env::var("ROWFRAME_PG_TLS_NAME").expect("set ROWFRAME_PG_TLS_NAME");
        let ca = env::var_os("ROWFRAME_PG_CA").expect("set ROWFRAME_PG_CA to the PEM CA file");
        // A second valid CA file enables the certificate-chain rejection check.
        let wrong_ca = env::var_os("ROWFRAME_PG_WRONG_CA");
        Self {
            name,
            config: load(&ca),
            wrong_roots: wrong_ca.as_deref().map(load),
        }
    }
}

#[cfg(feature = "postgres-tls")]
fn assert_certificate_rejected(error: Option<Error>) {
    let error = error.expect("TLS accepted an invalid server certificate");
    let cause = match &error {
        Error::Postgres(PostgresError::Tls(error)) => Some(error),
        Error::Io(error) => error.get_ref().and_then(|cause| cause.downcast_ref()),
        _ => None,
    };
    assert!(
        matches!(cause, Some(rustls::Error::InvalidCertificate(_))),
        "{error}"
    );
}

fn numeric(number: &str) -> Param<'_> {
    Param::Text(pg_types::Numeric, number)
}

fn response_buffer() -> (Vec<u8>, Range<usize>) {
    let buffer = Vec::<u8>::with_capacity(512 * 1024);
    let start = buffer.as_ptr().addr();
    let addresses = start..start + buffer.capacity();
    (buffer, addresses)
}

fn assert_borrowed(field: Field<'_>, expected: &[u8], addresses: &Range<usize>) {
    let bytes = field.as_bytes().unwrap();
    assert!(bytes == expected, "unexpected field bytes");
    assert!(addresses.contains(&bytes.as_ptr().addr()));
    assert!(addresses.contains(&(bytes.as_ptr_range().end.addr() - 1)));
}

fn assert_result(response: Response<'_>, number: &str, payload: &[u8], addresses: &Range<usize>) {
    let mut rows = response.rows();
    let mut fields = rows.next().unwrap().fields();
    let numeric = fields.next().unwrap().unwrap();
    let blob = fields.next().unwrap().unwrap();
    let null = fields.next().unwrap().unwrap();

    assert_eq!(numeric.format(), Text);
    assert_eq!(<&str>::try_from(numeric).unwrap(), number);
    assert_borrowed(numeric, number.as_bytes(), addresses);
    assert_eq!(blob.format(), Binary);
    assert_borrowed(blob, payload, addresses);
    assert_eq!(null.format(), Text);
    assert!(null.is_null());
    assert!(fields.next().is_none());
    assert!(rows.next().is_none());
}

fn assert_warmed_result(
    response: Response<'_>,
    payload: &[u8],
    addresses: &Range<usize>,
    query_counter: Option<AllocationCounter>,
) {
    let (counter, description) = match query_counter {
        Some(counter) => (counter, "warmed TCP query and field iteration allocated"),
        None => (AllocationCounter::start(), "TLS field iteration allocated"),
    };
    assert_result(response, "1.2500", payload, addresses);
    counter.assert_zero(description);
}

fn assert_tls(response: Response<'_>, expected: bool) {
    let mut rows = response.rows();
    let mut fields = rows.next().unwrap().fields();
    assert_eq!(
        bool::try_from(fields.next().unwrap().unwrap()).unwrap(),
        expected
    );
    assert!(fields.next().is_none());
    assert!(rows.next().is_none());
}

fn assert_int_rows(response: &impl RowSource, expected: &[i32]) {
    let actual: Vec<i32> = response
        .rows()
        .map(|row| row.fields().next().unwrap().unwrap().try_into().unwrap())
        .collect();
    assert_eq!(actual, expected);
}

fn check_sync(connection: &mut PostgresConnection<'_>, addresses: &Range<usize>, tls: bool) {
    let payload = vec![0xa5; 96 * 1024];
    let number = numeric("0001.2500");
    let bytes = payload.as_slice();
    let first: [&dyn ToSql; 3] = [&number, &bytes, &NULL_UUID];
    assert_result(
        connection.query_raw(QUERY, &first, FORMATS).unwrap(),
        "1.2500",
        &payload,
        addresses,
    );
    let counter = (!tls).then(AllocationCounter::start);
    let response = connection.query_raw(QUERY, &first, FORMATS).unwrap();
    assert_warmed_result(response, &payload, addresses, counter);

    let result = connection.query_raw("SELECT 1 / 0", &[], Binary);
    assert!(
        matches!(result, Err(Error::Postgres(PostgresError::Server { sqlstate: Some(code), .. })) if code == *b"22012")
    );

    {
        let mut statement = connection
            .prepare_typed_raw(QUERY, &TYPES, FORMATS)
            .unwrap();
        assert_result(
            statement.query(&first).unwrap(),
            "1.2500",
            &payload,
            addresses,
        );
        let second: &[u8] = b"\0\xff";
        assert_result(
            statement
                .query(&[&numeric("-0.125"), &second, &NULL_UUID])
                .unwrap(),
            "-0.125",
            second,
            addresses,
        );
    }

    assert_eq!(
        connection
            .execute(
                "CREATE TEMP TABLE rowframe_execute (id int PRIMARY KEY)",
                &[]
            )
            .unwrap()
            .rows_affected(),
        0,
    );
    {
        let mut statement = connection
            .prepare_typed_raw(
                "INSERT INTO rowframe_execute VALUES ($1), ($2)",
                &[ParamType::Integer; 2],
                Binary,
            )
            .unwrap();
        assert_eq!(
            statement
                .execute(&[&1_i32, &2_i32])
                .unwrap()
                .rows_affected(),
            2
        );
        let Err(Error::Postgres(error)) = statement.execute(&[&1_i32, &3_i32]) else {
            panic!("expected primary-key error");
        };
        assert_eq!(error.sqlstate(), Some("23505"));
        assert_eq!(error.constraint(), Some("rowframe_execute_pkey"));
    }
    assert_eq!(
        connection
            .execute("DELETE FROM rowframe_execute WHERE id > 2", &[])
            .unwrap()
            .rows_affected(),
        0,
    );

    assert_tls(connection.query_raw(CHECK_TLS, &[], Binary).unwrap(), tls);
    assert_eq!(
        connection.query_scalar::<bool>(CHECK_TLS, &[]).unwrap(),
        tls
    );
}

#[test]
#[ignore = "requires a TCP PostgreSQL server and ROWFRAME_PG_TCP, ROWFRAME_PG_USER, ROWFRAME_PG_DATABASE, ROWFRAME_PG_PASSWORD"]
fn postgres_tcp_results() {
    let pg = LivePostgres::from_env();
    let (mut buffer, addresses) = response_buffer();
    let mut connection =
        PostgresConnection::connect_tcp(pg.address.as_str(), pg.credentials(), &mut buffer)
            .unwrap();
    check_sync(&mut connection, &addresses, false);
}

#[test]
#[ignore = "requires a TCP PostgreSQL server and the ROWFRAME_PG_* test settings"]
fn postgres_tcp_batch_execute() {
    let pg = LivePostgres::from_env();
    let mut buffer = Vec::new();
    let mut connection =
        PostgresConnection::connect_tcp(pg.address.as_str(), pg.credentials(), &mut buffer)
            .unwrap();

    connection
        .batch_execute(
            "CREATE TEMP TABLE rowframe_batch_execute (id int PRIMARY KEY);
             DO $block$
             BEGIN
                 INSERT INTO rowframe_batch_execute VALUES (1);
                 INSERT INTO rowframe_batch_execute VALUES (2);
             END;
             $block$;
             SELECT repeat('x', 32768) FROM generate_series(1, 32);
             INSERT INTO rowframe_batch_execute VALUES (3) RETURNING id;",
        )
        .unwrap();
    connection.batch_execute(" -- no statements\n").unwrap();
    assert!(matches!(
        connection.batch_execute("INSERT INTO rowframe_batch_execute VALUES (6);\0SELECT 1"),
        Err(Error::InvalidInput(_))
    ));

    assert!(matches!(
        connection.batch_execute(
            "INSERT INTO rowframe_batch_execute VALUES (4);
             INSERT INTO rowframe_batch_execute VALUES (1);
             INSERT INTO rowframe_batch_execute VALUES (5);"
        ),
        Err(Error::Postgres(error)) if error.sqlstate() == Some("23505")
    ));
    assert_int_rows(
        &connection.query_raw(BATCH_IDS, &[], Binary).unwrap(),
        &[1, 2, 3],
    );
    drop(connection);
    assert!(buffer.capacity() < 32 * 32768);
}

#[test]
#[ignore = "requires a TCP PostgreSQL server and the ROWFRAME_PG_* test settings"]
fn postgres_tcp_blocking_transactions() {
    use rowframe::postgres::PostgresTransactionStatus::{FailedTransaction, Idle, InTransaction};

    let pg = LivePostgres::from_env();
    let mut reader_buffer = Vec::new();
    let mut writer_buffer = Vec::new();
    let mut reader =
        PostgresConnection::connect_tcp(pg.address.as_str(), pg.credentials(), &mut reader_buffer)
            .unwrap();
    let mut writer =
        PostgresConnection::connect_tcp(pg.address.as_str(), pg.credentials(), &mut writer_buffer)
            .unwrap();
    let table = format!("rowframe_transaction_snapshot_{}", std::process::id());
    let presence = "SELECT count(*) FROM pg_catalog.pg_class WHERE relname = $1";

    let mut snapshot = reader
        .begin_with(
            TransactionOptions::new()
                .isolation_level(IsolationLevel::RepeatableRead)
                .read_only(true),
        )
        .unwrap();
    assert_eq!(snapshot.transaction_status(), Some(InTransaction));
    assert_eq!(
        snapshot.query_scalar::<i64>(presence, &[&table]).unwrap(),
        0
    );
    writer
        .batch_execute(&format!(
            "CREATE TEMP TABLE {table} (id bigint PRIMARY KEY)"
        ))
        .unwrap();
    assert_eq!(
        snapshot.query_scalar::<i64>(presence, &[&table]).unwrap(),
        0
    );

    let savepoint = "read-only \"check";
    snapshot.savepoint(savepoint).unwrap();
    let denied = snapshot.batch_execute("CREATE TABLE rowframe_read_only_check (id bigint)");
    assert!(matches!(
        denied,
        Err(Error::Postgres(error)) if error.sqlstate() == Some("25006")
    ));
    assert_eq!(snapshot.transaction_status(), Some(FailedTransaction));
    snapshot.rollback_to(savepoint).unwrap();
    snapshot.release_savepoint(savepoint).unwrap();
    snapshot.commit().unwrap();
    assert_eq!(reader.transaction_status(), Some(Idle));
    assert_eq!(reader.query_scalar::<i64>(presence, &[&table]).unwrap(), 1);

    writer
        .batch_execute("SET default_transaction_read_only = on")
        .unwrap();
    let mut transaction = writer
        .begin_with(
            TransactionOptions::new()
                .isolation_level(IsolationLevel::ReadCommitted)
                .read_only(false),
        )
        .unwrap();
    assert!(
        transaction
            .query_scalar::<bool>(
                "SELECT current_setting('transaction_isolation') = 'read committed'
                     AND current_setting('transaction_read_only') = 'off'",
                &[],
            )
            .unwrap()
    );
    let insert = format!("INSERT INTO {table} VALUES (1)");
    transaction.batch_execute(&insert).unwrap();
    assert!(matches!(
        transaction.batch_execute(&insert),
        Err(Error::Postgres(error)) if error.sqlstate() == Some("23505")
    ));
    assert!(matches!(
        transaction.commit(),
        Err(Error::Postgres(PostgresError::TransactionRolledBack))
    ));
    assert_eq!(writer.transaction_status(), Some(Idle));
    assert_eq!(
        writer
            .query_scalar::<i64>(&format!("SELECT count(*) FROM {table}"), &[])
            .unwrap(),
        0
    );

    writer.batch_execute("BEGIN").unwrap();
    assert!(matches!(
        writer.begin(),
        Err(Error::Postgres(PostgresError::TransactionAlreadyOpen))
    ));
    writer.batch_execute("ROLLBACK").unwrap();
    assert_eq!(writer.transaction_status(), Some(Idle));
    drop(writer.begin().unwrap());
    assert!(writer.is_closed());
    assert_eq!(writer.transaction_status(), None);
}

#[cfg(feature = "postgres-tls")]
#[test]
#[ignore = "requires a TLS PostgreSQL server and ROWFRAME_PG_TCP, ROWFRAME_PG_USER, ROWFRAME_PG_DATABASE, ROWFRAME_PG_PASSWORD, ROWFRAME_PG_TLS_NAME, ROWFRAME_PG_CA"]
fn postgres_tls_results_and_verification() {
    let pg = LivePostgres::from_env();
    let tls = LiveTls::from_env();
    let (mut buffer, addresses) = response_buffer();
    let addr = pg.address.as_str();

    {
        let mut connection = PostgresConnection::connect_tls(
            addr,
            &tls.name,
            pg.credentials(),
            &tls.config,
            &mut buffer,
        )
        .unwrap();
        check_sync(&mut connection, &addresses, true);
    }

    assert_certificate_rejected(
        PostgresConnection::connect_tls(
            addr,
            "does-not-match.invalid",
            pg.credentials(),
            &tls.config,
            &mut buffer,
        )
        .err(),
    );
    if let Some(wrong_roots) = &tls.wrong_roots {
        assert_certificate_rejected(
            PostgresConnection::connect_tls(
                addr,
                &tls.name,
                pg.credentials(),
                wrong_roots,
                &mut buffer,
            )
            .err(),
        );
    }
}

#[cfg(feature = "postgres-async")]
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .unwrap()
}

#[cfg(feature = "postgres-async")]
async fn check_async<S: AsyncRead + AsyncWrite + Unpin + Send>(
    connection: &mut AsyncPostgresConnection<'_, S>,
    addresses: &Range<usize>,
    tls: bool,
) {
    let payload = vec![0xa5; 96 * 1024];
    let number = numeric("0001.2500");
    let bytes = payload.as_slice();
    let first: [&(dyn ToSql + Sync); 3] = [&number, &bytes, &NULL_UUID];
    assert_result(
        connection.query_raw(QUERY, &first, FORMATS).await.unwrap(),
        "1.2500",
        &payload,
        addresses,
    );
    // The current-thread runtime keeps the entire measured scope on this thread.
    let counter = (!tls).then(AllocationCounter::start);
    let response = connection.query_raw(QUERY, &first, FORMATS).await.unwrap();
    assert_warmed_result(response, &payload, addresses, counter);

    let result = connection.query_raw("SELECT 1 / 0", &[], Binary).await;
    assert!(
        matches!(result, Err(Error::Postgres(PostgresError::Server { sqlstate: Some(code), .. })) if code == *b"22012")
    );

    {
        let mut statement = connection
            .prepare_raw("SELECT $1::numeric, $2::bytea, $3::uuid", FORMATS)
            .await
            .unwrap();
        assert_result(
            statement.query(&first).await.unwrap(),
            "1.2500",
            &payload,
            addresses,
        );
        let second: &[u8] = b"\0\xff";
        assert_result(
            statement
                .query(&[&numeric("-0.125"), &second, &NULL_UUID])
                .await
                .unwrap(),
            "-0.125",
            second,
            addresses,
        );
        assert_eq!(statement.execute(&first).await.unwrap().rows_affected(), 1);
    }

    assert_tls(
        connection.query_raw(CHECK_TLS, &[], Binary).await.unwrap(),
        tls,
    );
    let number: i64 = connection
        .query_scalar("SELECT $1::bigint", &[&42_i64])
        .await
        .unwrap();
    let mut statement = connection
        .prepare_raw("SELECT $1::bigint WHERE $1 > 0", Text)
        .await
        .unwrap();
    assert_eq!(statement.query_scalar::<i64>(&[&number]).await.unwrap(), 42);
    assert_eq!(
        statement
            .query_scalar_optional::<i64>(&[&0_i64])
            .await
            .unwrap(),
        None
    );

    let mut snapshot = connection
        .begin_with(
            TransactionOptions::new()
                .isolation_level(IsolationLevel::RepeatableRead)
                .read_only(true),
        )
        .await
        .unwrap();
    assert!(
        snapshot
            .query_scalar::<bool>(
                "SELECT current_setting('transaction_isolation') = 'repeatable read'
                     AND current_setting('transaction_read_only') = 'on'",
                &[],
            )
            .await
            .unwrap()
    );
    snapshot.rollback().await.unwrap();

    // The same framing must work with direct receive buffers and TLS.
    let mut queue = rowframe::postgres::PostgresPipeline::new();
    queue.query("SELECT $1::int", &[&42_i32]).unwrap();
    queue.query("SELECT $1::int", &[&84_i32]).unwrap();
    let replies = connection.pipeline(&mut queue).await.unwrap();
    assert_eq!(replies.len(), 2);
    for (reply, expected) in replies.zip([42_i32, 84]) {
        let row = reply.unwrap().rows().next().unwrap();
        assert_eq!(row.fields().decode_next::<i32>().unwrap(), expected);
    }
    let mut stmt = connection.prepare("SELECT 42 / $1::int").await.unwrap();
    let mut replies = stmt
        .pipeline(&mut queue, [[&2_i32], [&0], [&7]])
        .await
        .unwrap();
    for expected in [Some(21), None, Some(6)] {
        let reply = replies.next().unwrap();
        if let Some(expected) = expected {
            let row = reply.unwrap().rows().next().unwrap();
            assert_eq!(row.fields().decode_next::<i32>().unwrap(), expected);
        } else {
            assert_eq!(
                reply.unwrap_err().as_postgres().unwrap().sqlstate(),
                Some("22012")
            );
        }
    }
}

#[cfg(feature = "postgres-async")]
#[test]
#[ignore = "requires a TCP PostgreSQL server and ROWFRAME_PG_TCP, ROWFRAME_PG_USER, ROWFRAME_PG_DATABASE, ROWFRAME_PG_PASSWORD"]
fn postgres_async_tcp_results() {
    let pg = LivePostgres::from_env();
    let (mut buffer, addresses) = response_buffer();
    runtime().block_on(async {
        let mut connection = AsyncPostgresConnection::connect_tcp(
            pg.address.as_str(),
            pg.credentials(),
            &mut buffer,
        )
        .await
        .unwrap();
        check_async(&mut connection, &addresses, false).await;
    });
}

#[cfg(feature = "postgres-async")]
#[test]
#[ignore = "requires a TCP PostgreSQL server and the ROWFRAME_PG_* test settings"]
fn postgres_async_tcp_batch_execute_savepoint() {
    use rowframe::postgres::PostgresTransactionStatus::{FailedTransaction, Idle, InTransaction};

    let pg = LivePostgres::from_env();
    runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut connection = AsyncPostgresConnection::connect_tcp(
            pg.address.as_str(),
            pg.credentials(),
            &mut buffer,
        )
        .await
        .unwrap();

        connection
            .batch_execute(
                "BEGIN;
                 CREATE TEMP TABLE rowframe_batch_execute (id int PRIMARY KEY);
                 INSERT INTO rowframe_batch_execute VALUES (1);
                 SAVEPOINT batch_start;",
            )
            .await
            .unwrap();
        assert_eq!(connection.transaction_status(), Some(InTransaction));

        assert!(matches!(
            connection.batch_execute(
                "INSERT INTO rowframe_batch_execute VALUES (2);
                 INSERT INTO rowframe_batch_execute VALUES (1);"
            ).await,
            Err(Error::Postgres(error)) if error.sqlstate() == Some("23505")
        ));
        assert_eq!(connection.transaction_status(), Some(FailedTransaction));

        connection
            .batch_execute(
                "ROLLBACK TO SAVEPOINT batch_start;
                 INSERT INTO rowframe_batch_execute VALUES (3);
                 COMMIT;",
            )
            .await
            .unwrap();
        assert_eq!(connection.transaction_status(), Some(Idle));
        assert_int_rows(&connection.query(BATCH_IDS, &[]).await.unwrap(), &[1, 3]);
    });
}

#[cfg(feature = "postgres-async")]
#[test]
#[ignore = "requires a TCP PostgreSQL server and the ROWFRAME_PG_* test settings"]
fn postgres_pooled_tcp_batch_execute_clears_prepared_state() {
    use rowframe::postgres::{BufferPool, PooledPostgresConnection};

    const SQL: &str = "SELECT $1::int";

    let pg = LivePostgres::from_env();
    runtime().block_on(async {
        let mut connection = PooledPostgresConnection::connect_tcp(
            pg.address.as_str(),
            pg.credentials(),
            BufferPool::new(1, 8192),
        )
        .await
        .unwrap();

        let response = connection.query_cached(SQL, &[&7_i32]).await.unwrap();
        assert_int_rows(&response, &[7]);

        connection
            .batch_execute("DEALLOCATE ALL; SELECT 42;")
            .await
            .unwrap();

        let response = connection.query_cached(SQL, &[&8_i32]).await.unwrap();
        assert_int_rows(&response, &[8]);

        assert!(matches!(
            connection.batch_execute("DEALLOCATE ALL; SELECT 1 / 0;").await,
            Err(Error::Postgres(error)) if error.sqlstate() == Some("22012")
        ));
        let response = connection.query_cached(SQL, &[&9_i32]).await.unwrap();
        assert_int_rows(&response, &[9]);
    });
}

#[cfg(feature = "postgres-async")]
#[test]
#[ignore = "requires a TCP PostgreSQL server and the ROWFRAME_PG_* test settings"]
fn postgres_async_tcp_row_batches() {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use rowframe::postgres::PostgresTransactionStatus::{FailedTransaction, Idle, InTransaction};

    const SERIES: &str = "SELECT n FROM generate_series(1, $1::int) AS n";
    const LATE_ERROR: &str = "SELECT 8 / (n - 3) FROM generate_series(1, 5) AS n";

    fn ints(batch: Response<'_>) -> Vec<i32> {
        batch
            .rows()
            .map(|row| row.fields().next().unwrap().unwrap().try_into().unwrap())
            .collect()
    }

    let pg = LivePostgres::from_env();
    runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(15), async {
            let mut buffer = Vec::new();
            let mut connection = AsyncPostgresConnection::connect_tcp(
                pg.address.as_str(),
                pg.credentials(),
                &mut buffer,
            )
            .await
            .unwrap();
            let size = NonZeroU32::new(2).unwrap();

            for count in [0, 4, 5] {
                let mut batches = connection.query_batches(SERIES, &[&count], size).await.unwrap();
                for expected in (1..=count).collect::<Vec<_>>().chunks(size.get() as usize) {
                    assert_eq!(ints(batches.next_batch().await.unwrap().unwrap()), expected);
                }
                assert!(batches.next_batch().await.unwrap().is_none());
                assert!(batches.next_batch().await.unwrap().is_none());
                drop(batches);
                assert_eq!(connection.transaction_status(), Some(Idle));
            }

            let mut batches = connection.query_batches(LATE_ERROR, &[], size).await.unwrap();
            assert_eq!(ints(batches.next_batch().await.unwrap().unwrap()), [-4, -8]);
            assert!(matches!(
                batches.next_batch().await,
                Err(Error::Postgres(PostgresError::Server { sqlstate: Some(code), .. })) if code == *b"22012"
            ));
            drop(batches);
            assert_eq!(connection.transaction_status(), Some(Idle));
            assert_eq!(ints(connection.query("SELECT 42", &[]).await.unwrap()), [42]);

            let mut tx = connection.begin().await.unwrap();
            let mut batches = tx.query_batches(LATE_ERROR, &[], size).await.unwrap();
            assert_eq!(ints(batches.next_batch().await.unwrap().unwrap()), [-4, -8]);
            batches.close().await.unwrap();
            assert_eq!(tx.transaction_status(), Some(InTransaction));

            let mut batches = tx.query_batches(LATE_ERROR, &[], size).await.unwrap();
            assert!(batches.next_batch().await.unwrap().is_some());
            assert!(batches.next_batch().await.is_err());
            drop(batches);
            assert_eq!(tx.transaction_status(), Some(FailedTransaction));
            tx.rollback().await.unwrap();
            assert_eq!(connection.transaction_status(), Some(Idle));

            assert!(matches!(
                connection.query_batches("SELECT FROM", &[], size).await,
                Err(Error::Postgres(PostgresError::Server { .. }))
            ));
            assert_eq!(ints(connection.query("SELECT 43", &[]).await.unwrap()), [43]);

            let mut batches = connection
                .query_batches("SELECT repeat('x', 1024) FROM generate_series(1, 257)", &[], size)
                .await
                .unwrap();
            let mut count = 0;
            while let Some(batch) = batches.next_batch().await.unwrap() {
                let rows = batch.row_count();
                assert!(rows <= size.get() as usize);
                count += rows;
            }
            assert_eq!(count, 257);
            drop(batches);
            drop(connection);
            assert!(buffer.capacity() < 257 * 1024);
        })
        .await
        .expect("PostgreSQL batch exchange did not finish");
    });
}

#[cfg(feature = "postgres-async")]
#[test]
#[ignore = "requires a TCP PostgreSQL server and ROWFRAME_PG_TCP, ROWFRAME_PG_USER, ROWFRAME_PG_DATABASE, ROWFRAME_PG_PASSWORD"]
fn postgres_async_listener_delivers_committed_notifications() {
    use std::time::Duration;
    use tokio::time::timeout;

    let pg = LivePostgres::from_env();
    runtime().block_on(async {
        let mut receive = Vec::new();
        let mut sender =
            AsyncPostgresConnection::connect_tcp(&pg.address[..], pg.credentials(), &mut receive)
                .await
                .unwrap();
        let mut listener = PostgresListener::connect_tcp(&pg.address[..], pg.credentials())
            .await
            .unwrap();
        let channel = format!("Rowframe \"worker\"; {}", std::process::id());
        let other = format!("rowframe_other_{}", std::process::id());
        listener.listen(&channel).await.unwrap();
        listener.listen(&other).await.unwrap();
        assert!(matches!(
            listener.listen("a\0b").await,
            Err(Error::InvalidInput(_))
        ));

        let pid = sender.query("SELECT pg_backend_pid()", &[]).await.unwrap();
        let pid =
            i32::try_from(pid.rows().next().unwrap().fields().next().unwrap().unwrap()).unwrap();
        let mut tx = sender.begin().await.unwrap();
        tx.execute(
            "SELECT pg_notify($1, $2)",
            &[&channel.as_str(), &"rolled back"],
        )
        .await
        .unwrap();
        assert!(
            timeout(Duration::from_millis(40), listener.recv())
                .await
                .is_err()
        );
        tx.rollback().await.unwrap();

        let mut tx = sender.begin().await.unwrap();
        tx.execute(
            "SELECT pg_notify($1, $2)",
            &[&channel.as_str(), &"approved é"],
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let received = timeout(Duration::from_secs(5), listener.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.process_id(), pid);
        assert_eq!(received.channel(), channel);
        assert_eq!(received.payload(), "approved é");

        listener.unlisten(&channel).await.unwrap();
        sender
            .execute(
                "SELECT pg_notify($1, $2)",
                &[&channel.as_str(), &"unsubscribed"],
            )
            .await
            .unwrap();
        sender
            .execute("SELECT pg_notify($1, $2)", &[&other.as_str(), &""])
            .await
            .unwrap();
        let received = timeout(Duration::from_secs(5), listener.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received.channel(), other);
        assert_eq!(received.payload(), "");

        listener.unlisten_all().await.unwrap();
        sender
            .execute(
                "SELECT pg_notify($1, $2)",
                &[&other.as_str(), &"unsubscribed"],
            )
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(40), listener.recv())
                .await
                .is_err()
        );
        assert!(!listener.is_closed());
    });
}

#[cfg(feature = "postgres-async")]
#[test]
#[ignore = "requires a disposable TCP PostgreSQL server and ROWFRAME_PG_* test settings"]
fn postgres_async_listener_reports_disconnect_and_can_resubscribe() {
    use std::time::Duration;
    use tokio::time::timeout;

    let pg = LivePostgres::from_env();
    runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut control =
            AsyncPostgresConnection::connect_tcp(&pg.address[..], pg.credentials(), &mut buffer)
                .await
                .unwrap();
        let mut listener = PostgresListener::connect_tcp(&pg.address[..], pg.credentials())
            .await
            .unwrap();
        let channel = format!("rowframe_reconnect_{}", std::process::id());
        listener.listen(&channel).await.unwrap();
        let listen_command = format!("LISTEN \"{channel}\"");
        let result = control.query(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
             WHERE datname = current_database() AND usename = current_user
               AND query = $1 AND pid <> pg_backend_pid()",
            &[&listen_command.as_str()],
        ).await.unwrap();
        let mut rows = result.rows();
        assert!(bool::try_from(rows.next().unwrap().fields().next().unwrap().unwrap()).unwrap());
        assert!(rows.next().is_none());

        let error = timeout(Duration::from_secs(5), listener.recv()).await.unwrap().unwrap_err();
        assert!(matches!(error, Error::Postgres(PostgresError::Server { sqlstate: Some(code), .. }) if code == *b"57P01"));
        assert!(listener.is_closed());
        let mut listener = PostgresListener::connect_tcp(&pg.address[..], pg.credentials())
            .await
            .unwrap();
        listener.listen(&channel).await.unwrap();
        control.execute("SELECT pg_notify($1, $2)", &[&channel.as_str(), &"reconnected"])
            .await
            .unwrap();
        let received = timeout(Duration::from_secs(5), listener.recv()).await.unwrap().unwrap();
        assert_eq!(received.payload(), "reconnected");
    });
}

#[cfg(feature = "postgres-async-tls")]
#[test]
#[ignore = "requires a TLS PostgreSQL server and ROWFRAME_PG_TCP, ROWFRAME_PG_USER, ROWFRAME_PG_DATABASE, ROWFRAME_PG_PASSWORD, ROWFRAME_PG_TLS_NAME, ROWFRAME_PG_CA"]
fn postgres_async_tls_results_and_verification() {
    let pg = LivePostgres::from_env();
    let tls = LiveTls::from_env();
    let (mut buffer, addresses) = response_buffer();
    let addr = pg.address.as_str();

    runtime().block_on(async {
        {
            let mut connection = AsyncPostgresConnection::connect_tls(
                addr,
                &tls.name,
                pg.credentials(),
                &tls.config,
                &mut buffer,
            )
            .await
            .unwrap();
            check_async(&mut connection, &addresses, true).await;

            let mut listener =
                PostgresListener::connect_tls(addr, &tls.name, pg.credentials(), &tls.config)
                    .await
                    .unwrap();
            let channel = format!("rowframe_tls_listener_{}", std::process::id());
            listener.listen(&channel).await.unwrap();
            connection
                .execute(
                    "SELECT pg_notify($1, $2)",
                    &[&channel.as_str(), &"over TLS"],
                )
                .await
                .unwrap();
            let received = tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(received.payload(), "over TLS");
        }

        assert_certificate_rejected(
            AsyncPostgresConnection::connect_tls(
                addr,
                "does-not-match.invalid",
                pg.credentials(),
                &tls.config,
                &mut buffer,
            )
            .await
            .err(),
        );
        if let Some(wrong_roots) = &tls.wrong_roots {
            assert_certificate_rejected(
                AsyncPostgresConnection::connect_tls(
                    addr,
                    &tls.name,
                    pg.credentials(),
                    wrong_roots,
                    &mut buffer,
                )
                .await
                .err(),
            );
        }
    });
}

#[cfg(feature = "postgres-async")]
#[test]
fn postgres_async_dropped_query_closes_socket() {
    use std::future::{Future, poll_fn};
    use std::pin::pin;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_body(stream: &mut TcpStream) {
        let length = stream.read_u32().await.unwrap();
        assert!((4..=1024).contains(&length));
        let mut body = [0; 1020];
        stream
            .read_exact(&mut body[..length as usize - 4])
            .await
            .unwrap();
    }

    runtime().block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                read_body(&mut stream).await;
                // AuthenticationOk, then ReadyForQuery in the idle state.
                stream
                    .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                    .await
                    .unwrap();
                for tag in b"PBES" {
                    assert_eq!(stream.read_u8().await.unwrap(), *tag);
                    read_body(&mut stream).await;
                }
                stream
            });

            let credentials = PostgresCredentials {
                user: "rowframe",
                database: "rowframe",
                password: None,
            };
            let mut buffer = Vec::new();
            let mut connection =
                AsyncPostgresConnection::connect_tcp(addr, credentials, &mut buffer)
                    .await
                    .unwrap();
            let mut peer = {
                let mut server = pin!(server);
                let mut query = pin!(connection.query_raw("SELECT 1", &[], Binary));
                poll_fn(|cx| {
                    assert!(query.as_mut().poll(cx).is_pending());
                    server.as_mut().poll(cx)
                })
                .await
                .unwrap()
            };

            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            assert!(connection.query_raw("SELECT 2", &[], Binary).await.is_err());
        })
        .await
        .expect("PostgreSQL socket stayed open after dropping a pending query");
    });
}

#[cfg(feature = "postgres-async-tls")]
#[test]
#[ignore = "requires a TLS PostgreSQL server and the ROWFRAME_PG_* TLS test settings"]
fn postgres_async_tls_pooled_results() {
    use rowframe::postgres::{BufferPool, PooledPostgresConnection};

    let pg = LivePostgres::from_env();
    let tls = LiveTls::from_env();
    runtime().block_on(async {
        let mut db = PooledPostgresConnection::connect_tls(
            pg.address.as_str(),
            &tls.name,
            pg.credentials(),
            &tls.config,
            BufferPool::new(2, 8192),
        )
        .await
        .unwrap();
        let mut tx = db
            .begin_with(TransactionOptions::new().isolation_level(IsolationLevel::Serializable))
            .await
            .unwrap();
        tx.batch_execute(
            "CREATE TEMP TABLE rowframe_batch_tls (id bigint NOT NULL);
             INSERT INTO rowframe_batch_tls VALUES (7) RETURNING id;",
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            db.query_scalar_optional::<Option<i64>>("SELECT NULL::bigint", &[])
                .await
                .unwrap(),
            Some(None)
        );
        let first = db
            .query_raw("SELECT id FROM rowframe_batch_tls", &[], Binary)
            .await
            .unwrap()
            .take_buffer()
            .unwrap();
        let mut stmt = db.prepare("SELECT $1::bigint").await.unwrap();
        let second = stmt.query(&[&8_i64]).await.unwrap().take_buffer().unwrap();
        let third = stmt.query(&[&9_i64]).await.unwrap().take_buffer().unwrap();
        let scalar = stmt.query_scalar::<i64>(&[&10_i64]).await.unwrap();
        drop(db);
        assert_eq!(scalar, 10);

        let allocations = AllocationCounter::start();
        for (response, expected) in [(&first, 7), (&second, 8), (&third, 9)] {
            let row = response.rows().next().unwrap();
            let value: i64 = row.fields().next().unwrap().unwrap().try_into().unwrap();
            assert_eq!(value, expected);
        }
        allocations.assert_zero("pooled TLS field iteration allocated");
    });
}

#[cfg(all(feature = "postgres-config", feature = "postgres-async-tls"))]
#[test]
#[ignore = "requires a TLS PostgreSQL server and the ROWFRAME_PG_* TLS test settings"]
fn postgres_config_uses_the_same_verified_startup_for_queries_and_listeners() {
    use std::net::ToSocketAddrs;
    use std::time::Duration;

    use rowframe::postgres::{
        BufferPool, PostgresConnectionConfig, PostgresConnectionDefaults,
        PostgresConnectionOptions, PostgresTransport,
    };
    use tokio::time::timeout;
    use url::Url;

    let pg = LivePostgres::from_env();
    let tls = LiveTls::from_env();
    let address = pg.address.to_socket_addrs().unwrap().next().unwrap();
    let mut url = Url::parse(&format!("postgresql://{}:{}", tls.name, address.port())).unwrap();
    url.set_username(&pg.user).unwrap();
    url.set_path(&pg.database);
    url.query_pairs_mut()
        .append_pair("hostaddr", &address.ip().to_string())
        .append_pair("sslmode", "verify-full")
        .append_pair("application_name", "rowframe configuration test")
        .append_pair("options[lock_timeout]", "2s");
    let mut options =
        PostgresConnectionOptions::from_url(&url, PostgresConnectionDefaults::default()).unwrap();
    options.password = Some(pg.password.into_bytes());
    let config =
        PostgresConnectionConfig::new(options, PostgresTransport::Tls(tls.config)).unwrap();

    runtime().block_on(async {
        let mut connection = config.connect(BufferPool::new(1, 8192)).await.unwrap();
        assert!(
            connection
                .query_scalar::<bool>(CHECK_TLS, &[])
                .await
                .unwrap()
        );
        let mut listener = config
            .connect_subscribed_listener(&["rowframe_config"])
            .await
            .unwrap();
        assert!(
            connection
                .query_scalar::<bool>(
                    "SELECT current_setting('lock_timeout') = '2s' AND count(*) = 2
               FROM pg_stat_activity JOIN pg_stat_ssl USING (pid)
              WHERE application_name = 'rowframe configuration test' AND ssl",
                    &[],
                )
                .await
                .unwrap()
        );
        connection
            .execute("SELECT pg_notify('rowframe_config', 'ready')", &[])
            .await
            .unwrap();
        let notification = timeout(Duration::from_secs(2), listener.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(notification.payload(), "ready");
    });
}

#[cfg(all(feature = "postgres-deadpool", feature = "postgres-async-tls"))]
#[test]
#[ignore = "requires a TLS PostgreSQL server and the ROWFRAME_PG_* TLS test settings"]
fn postgres_async_tls_deadpool_recycling() {
    use std::sync::Arc;

    use deadpool::managed::{Object, Pool};
    use rowframe::postgres::deadpool::{PostgresManager, Recycling};
    use rowframe::postgres::{BufferPool, PooledPostgresConnection, PostgresTransactionStatus};

    let settings = Arc::new((LivePostgres::from_env(), LiveTls::from_env()));
    let buffers = BufferPool::with_capacity_limit(2, 8192, 16 * 1024);
    let connect = move || {
        let settings = Arc::clone(&settings);
        let buffers = buffers.clone();
        async move {
            let (pg, tls) = settings.as_ref();
            PooledPostgresConnection::connect_tls(
                pg.address.as_str(),
                &tls.name,
                pg.credentials(),
                &tls.config,
                buffers,
            )
            .await
        }
    };

    runtime().block_on(async {
        for recycling in [Recycling::Fast, Recycling::Verify, Recycling::Reset] {
            let manager = PostgresManager::new(connect.clone()).with_recycling(recycling);
            let pool = Pool::builder(manager).max_size(1).build().unwrap();
            let (id, result) = {
                let mut conn = pool.get().await.unwrap();
                let id = Object::id(&conn);
                let _ = conn
                    .query("SET application_name = 'rowframe_pool'", &[])
                    .await
                    .unwrap();
                let mut stmt = conn.prepare_raw("SELECT 42::bigint", Binary).await.unwrap();
                (id, stmt.query(&[]).await.unwrap().take_buffer().unwrap())
            };

            let mut conn = pool.get().await.unwrap();
            assert_eq!(Object::id(&conn), id);
            assert_eq!(
                i64::try_from(
                    result
                        .rows()
                        .next()
                        .unwrap()
                        .fields()
                        .next()
                        .unwrap()
                        .unwrap()
                )
                .unwrap(),
                42
            );

            let session = conn
                .query_raw(
                    "SELECT current_setting('application_name') = 'rowframe_pool', \
                EXISTS (SELECT FROM pg_prepared_statements WHERE name = 'rowframe')",
                    &[],
                    Binary,
                )
                .await
                .unwrap();
            let mut fields = session.rows().next().unwrap().fields();
            assert_eq!(
                bool::try_from(fields.next().unwrap().unwrap()).unwrap(),
                recycling != Recycling::Reset
            );
            assert_eq!(
                bool::try_from(fields.next().unwrap().unwrap()).unwrap(),
                recycling != Recycling::Reset
            );

            let _ = conn.query("BEGIN", &[]).await.unwrap();
            let _ = conn.query("ROLLBACK", &[]).await.unwrap();
            assert_eq!(
                conn.transaction_status(),
                Some(PostgresTransactionStatus::Idle)
            );
            drop(conn);
            let mut conn = pool.get().await.unwrap();
            assert_eq!(Object::id(&conn), id);

            let _ = conn.query("BEGIN", &[]).await.unwrap();
            assert_eq!(
                conn.transaction_status(),
                Some(PostgresTransactionStatus::InTransaction)
            );
            drop(conn);
            let mut conn = pool.get().await.unwrap();
            let replacement_id = Object::id(&conn);
            assert_ne!(replacement_id, id);

            let _ = conn.query("BEGIN", &[]).await.unwrap();
            assert!(matches!(
                conn.query_raw("SELECT 1 / 0", &[], Binary).await,
                Err(Error::Postgres(PostgresError::Server { .. }))
            ));
            assert_eq!(
                conn.transaction_status(),
                Some(PostgresTransactionStatus::FailedTransaction)
            );
            drop(conn);
            assert_ne!(Object::id(&pool.get().await.unwrap()), replacement_id);
        }
    });
}

#[cfg(feature = "postgres-async")]
#[test]
#[ignore = "requires a TCP PostgreSQL server and the ROWFRAME_PG_* test settings"]
fn postgres_pipeline_drains_errors_preserves_order_and_updates_session_state() {
    use rowframe::postgres::{
        BufferPool, PooledPostgresConnection, PostgresPipeline, PostgresTransactionStatus,
    };
    let pg = LivePostgres::from_env();
    runtime()
        .block_on(async {
            let mut db = PooledPostgresConnection::connect_tcp(
                pg.address.as_str(),
                pg.credentials(),
                BufferPool::new(1, 8192),
            )
            .await?;
            let mut pipeline = PostgresPipeline::new();
            let saved = db.query_cached("SELECT 12", &[]).await?.take_buffer()?;
            pipeline.query("SELECT $1::text", &[&"before"])?;
            pipeline.query("SELECT 1/0", &[])?;
            pipeline.query("SELECT $1::text", &[&"after"])?;
            {
                let mut results = db.pipeline(&mut pipeline).await?;
                assert_eq!(results.len(), 3);
                for value in ["before", "after"] {
                    let reply = results.next().unwrap()?;
                    let read: &str = reply.rows().next().unwrap().fields().decode_next()?;
                    assert_eq!(read, value);
                    if value == "before" {
                        let error = results.next().unwrap().unwrap_err();
                        assert_eq!(error.as_postgres().unwrap().sqlstate(), Some("22012"));
                    }
                }
            }
            assert_eq!(saved.rows().count(), 1);
            pipeline.query("BEGIN", &[])?;
            pipeline.query("SELECT 1/0", &[])?;
            pipeline.query("SELECT 1", &[])?;
            {
                let mut results = db.pipeline(&mut pipeline).await?;
                assert_eq!(results.next().unwrap()?.rows_affected(), 0);
                for state in ["22012", "25P02"] {
                    let error = results.next().unwrap().unwrap_err();
                    assert_eq!(error.as_postgres().unwrap().sqlstate(), Some(state));
                }
            }
            assert_eq!(
                db.transaction_status(),
                Some(PostgresTransactionStatus::FailedTransaction)
            );
            pipeline.query("ROLLBACK", &[])?;
            pipeline.query("DISCARD ALL", &[])?;
            pipeline.query("SELECT generate_series(1, 2000)", &[])?;
            drop(db.pipeline(&mut pipeline).await?);
            assert_eq!(
                db.transaction_status(),
                Some(PostgresTransactionStatus::Idle)
            );
            assert_eq!(db.query_cached("SELECT 12", &[]).await?.rows().count(), 1);
            let mut stmt = db
                .prepare_typed_raw(
                    "SELECT $1::int, $1::text",
                    &[ParamType::Integer],
                    PostgresFormats::PerColumn(&[Binary, Text]),
                )
                .await?;
            let values = [17_i32, 23, 42];
            assert!(matches!(
                stmt.pipeline(&mut pipeline, [[&1_i32, &2]]).await,
                Err(Error::ParameterCount { .. })
            ));
            pipeline.query("SELECT 1", &[])?;
            assert!(matches!(
                stmt.pipeline(&mut pipeline, [[&1_i32]]).await,
                Err(Error::InvalidInput(_))
            ));
            assert_eq!(pipeline.len(), 1);
            pipeline.clear();
            for warm in [false, true] {
                let counter = warm.then(AllocationCounter::start);
                let results = stmt
                    .pipeline(&mut pipeline, values.iter().map(|id| [id]))
                    .await?;
                assert_eq!(results.len(), 3);
                for (reply, expected) in results.zip(values) {
                    let row = reply?.rows().next().unwrap();
                    let mut fields = row.fields();
                    assert_eq!(fields.decode_next::<i32>()?, expected);
                    assert_eq!(
                        fields.decode_next::<&str>()?.parse::<i32>().unwrap(),
                        expected
                    );
                }
                if let Some(counter) = counter {
                    counter.assert_zero("warm prepared pipeline allocated");
                }
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}
