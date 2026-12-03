#![cfg(feature = "postgres-tcp")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::env;
use std::ops::Range;

#[cfg(feature = "postgres-async")]
use rowframe::AsyncPostgresConnection;
use rowframe::Connection;
#[cfg(feature = "postgres-tls")]
use rowframe::PostgresTlsConfig;
use rowframe::{
    Error, Field, Param, ParamType, PostgresCredentials, PostgresFormat, PostgresFormats, Response,
};
#[cfg(feature = "postgres-async")]
use tokio::io::{AsyncRead, AsyncWrite};

use PostgresFormat::{Binary, Text};

const QUERY: &str = "SELECT $1, $2, $3";
const TYPES: [ParamType; 3] = [ParamType::Numeric, ParamType::Bytea, ParamType::Uuid];
const FORMATS: PostgresFormats<'_> = PostgresFormats::PerColumn(&[Text, Binary, Text]);
const CHECK_TLS: &str =
    "SELECT ssl FROM pg_catalog.pg_stat_ssl WHERE pid = pg_catalog.pg_backend_pid()";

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
        Error::Tls(error) => Some(error),
        Error::Io(error) => error.get_ref().and_then(|cause| cause.downcast_ref()),
        _ => None,
    };
    assert!(
        matches!(cause, Some(rustls::Error::InvalidCertificate(_))),
        "{error}"
    );
}

fn params<'a>(number: &'a str, payload: &'a [u8]) -> [Param<'a>; 3] {
    [
        Param::TypedText {
            ty: ParamType::Numeric,
            value: Some(number),
        },
        Param::Blob(payload),
        Param::TypedText {
            ty: ParamType::Uuid,
            value: None,
        },
    ]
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

fn check_sync(connection: &mut Connection<'_>, addresses: &Range<usize>, tls: bool) {
    let payload = vec![0xa5; 96 * 1024];
    let first = params("0001.2500", &payload);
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
    assert!(matches!(result, Err(Error::Postgres { sqlstate: Some(code) }) if code == *b"22012"));

    {
        let mut statement = connection.prepare_raw(QUERY, &TYPES, FORMATS).unwrap();
        assert_result(
            statement.query(&first).unwrap(),
            "1.2500",
            &payload,
            addresses,
        );
        let second = b"\0\xff";
        assert_result(
            statement.query(&params("-0.125", second)).unwrap(),
            "-0.125",
            second,
            addresses,
        );
    }

    assert_tls(connection.query_raw(CHECK_TLS, &[], Binary).unwrap(), tls);
}

#[test]
#[ignore = "requires a TCP PostgreSQL server and ROWFRAME_PG_TCP, ROWFRAME_PG_USER, ROWFRAME_PG_DATABASE, ROWFRAME_PG_PASSWORD"]
fn postgres_tcp_results() {
    let pg = LivePostgres::from_env();
    let (mut buffer, addresses) = response_buffer();
    let mut connection =
        Connection::postgres_tcp(pg.address.as_str(), pg.credentials(), &mut buffer).unwrap();
    check_sync(&mut connection, &addresses, false);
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
        let mut connection =
            Connection::postgres_tls(addr, &tls.name, pg.credentials(), &tls.config, &mut buffer)
                .unwrap();
        check_sync(&mut connection, &addresses, true);
    }

    assert_certificate_rejected(
        Connection::postgres_tls(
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
            Connection::postgres_tls(addr, &tls.name, pg.credentials(), wrong_roots, &mut buffer)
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
async fn check_async<S: AsyncRead + AsyncWrite + Unpin>(
    connection: &mut AsyncPostgresConnection<'_, S>,
    addresses: &Range<usize>,
    tls: bool,
) {
    let payload = vec![0xa5; 96 * 1024];
    let first = params("0001.2500", &payload);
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
    assert!(matches!(result, Err(Error::Postgres { sqlstate: Some(code) }) if code == *b"22012"));

    {
        let mut statement = connection
            .prepare_raw(QUERY, &TYPES, FORMATS)
            .await
            .unwrap();
        assert_result(
            statement.query(&first).await.unwrap(),
            "1.2500",
            &payload,
            addresses,
        );
        let second = b"\0\xff";
        assert_result(
            statement.query(&params("-0.125", second)).await.unwrap(),
            "-0.125",
            second,
            addresses,
        );
    }

    assert_tls(
        connection.query_raw(CHECK_TLS, &[], Binary).await.unwrap(),
        tls,
    );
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
    use rowframe::{BufferPool, PooledPostgresConnection};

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
        let first = db.query_raw("SELECT 7::bigint", &[], Binary).await.unwrap();
        let mut stmt = db
            .prepare_raw("SELECT $1", &[ParamType::BigInt], Binary)
            .await
            .unwrap();
        let second = stmt.query(&[Param::I64(8)]).await.unwrap();
        let third = stmt.query(&[Param::I64(9)]).await.unwrap();
        drop(db);

        let allocations = AllocationCounter::start();
        for (response, expected) in [(&first, 7), (&second, 8), (&third, 9)] {
            let row = response.rows().next().unwrap();
            let value: i64 = row.fields().next().unwrap().unwrap().try_into().unwrap();
            assert_eq!(value, expected);
        }
        allocations.assert_zero("pooled TLS field iteration allocated");
    });
}

#[cfg(all(feature = "postgres-deadpool", feature = "postgres-async-tls"))]
#[test]
#[ignore = "requires a TLS PostgreSQL server and the ROWFRAME_PG_* TLS test settings"]
fn postgres_async_tls_deadpool_recycling() {
    use std::sync::Arc;

    use deadpool::managed::{Object, Pool};
    use rowframe::deadpool::{PostgresManager, Recycling};
    use rowframe::{BufferPool, PooledPostgresConnection, PostgresTransactionStatus};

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
        for recycling in [Recycling::Fast, Recycling::Reset] {
            let manager = PostgresManager::new(connect.clone()).with_recycling(recycling);
            let pool = Pool::builder(manager).max_size(1).build().unwrap();
            let (id, result) = {
                let mut conn = pool.get().await.unwrap();
                let id = Object::id(&conn);
                drop(
                    conn.query("SET application_name = 'rowframe_pool'", &[], &[])
                        .await
                        .unwrap(),
                );
                let mut stmt = conn
                    .prepare_raw("SELECT 42::bigint", &[], Binary)
                    .await
                    .unwrap();
                (id, stmt.query(&[]).await.unwrap())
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
                recycling == Recycling::Fast
            );
            assert_eq!(
                bool::try_from(fields.next().unwrap().unwrap()).unwrap(),
                recycling == Recycling::Fast
            );

            drop(conn.query("BEGIN", &[], &[]).await.unwrap());
            drop(conn.query("ROLLBACK", &[], &[]).await.unwrap());
            assert_eq!(
                conn.transaction_status(),
                Some(PostgresTransactionStatus::Idle)
            );
            drop(conn);
            let mut conn = pool.get().await.unwrap();
            assert_eq!(Object::id(&conn), id);

            drop(conn.query("BEGIN", &[], &[]).await.unwrap());
            assert_eq!(
                conn.transaction_status(),
                Some(PostgresTransactionStatus::InTransaction)
            );
            drop(conn);
            let mut conn = pool.get().await.unwrap();
            let replacement_id = Object::id(&conn);
            assert_ne!(replacement_id, id);

            drop(conn.query("BEGIN", &[], &[]).await.unwrap());
            assert!(matches!(
                conn.query_raw("SELECT 1 / 0", &[], Binary).await,
                Err(Error::Postgres { .. })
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
