use std::mem;
use std::ops::Range;
#[cfg(unix)]
use std::path::Path;

use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpStream, ToSocketAddrs};
#[cfg(feature = "postgres-async-tls")]
use tokio_rustls::client::TlsStream;

use super::asynchronous::{AsyncPostgresConnection, Database, prepare_message, query_message};
use super::encode::{self, Part};
use super::receive::{Phase, PostgresTransactionStatus};
#[cfg(feature = "postgres-async-tls")]
use super::tls::PostgresTlsConfig;
use crate::buffer_pool::BufferLease;
use crate::{
    BufferPool, ColumnType, Error, Param, ParamType, PooledResponse, PostgresCredentials,
    PostgresFormats, ResultLayout, validate_parameters,
};

/// A Tokio PostgreSQL connection that leases receive buffers from a [`BufferPool`].
///
/// Each completed response owns its lease and can outlive the connection. A
/// dropped in-flight query or prepare closes the connection and returns its lease.
#[must_use]
pub struct PooledPostgresConnection<S> {
    database: Database<S>,
    buffers: BufferPool,
    read_ahead: Vec<u8>,
}

impl PooledPostgresConnection<TcpStream> {
    /// Connect over plain TCP and acquire result buffers from `buffers`.
    pub async fn connect_tcp(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        buffers: BufferPool,
    ) -> Result<Self, Error> {
        let mut lease = buffers.acquire()?;
        let db = AsyncPostgresConnection::connect_tcp(addr, credentials, &mut lease.buffer).await?;
        Self::from_connected(db.database, buffers, &lease.buffer)
    }
}

#[cfg(unix)]
impl PooledPostgresConnection<UnixStream> {
    /// Connect over a Unix-domain socket and acquire result buffers from `buffers`.
    pub async fn connect_unix(
        path: impl AsRef<Path>,
        credentials: PostgresCredentials<'_>,
        buffers: BufferPool,
    ) -> Result<Self, Error> {
        let mut lease = buffers.acquire()?;
        let db =
            AsyncPostgresConnection::connect_unix(path, credentials, &mut lease.buffer).await?;
        Self::from_connected(db.database, buffers, &lease.buffer)
    }
}

#[cfg(feature = "postgres-async-tls")]
impl PooledPostgresConnection<TlsStream<TcpStream>> {
    /// Connect over TLS with the supplied trust configuration and server name.
    pub async fn connect_tls(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        tls_config: &PostgresTlsConfig,
        buffers: BufferPool,
    ) -> Result<Self, Error> {
        let mut lease = buffers.acquire()?;
        let db = AsyncPostgresConnection::connect_tls(
            addr,
            server_name,
            credentials,
            tls_config,
            &mut lease.buffer,
        )
        .await?;
        Self::from_connected(db.database, buffers, &lease.buffer)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> PooledPostgresConnection<S> {
    fn from_connected(
        database: Database<S>,
        buffers: BufferPool,
        buffer: &[u8],
    ) -> Result<Self, Error> {
        let mut connection = Self {
            database,
            buffers,
            read_ahead: Vec::new(),
        };
        connection.save_read_ahead(buffer)?;
        Ok(connection)
    }

    /// Return whether the local connection has already been closed.
    pub fn is_closed(&self) -> bool {
        self.database.stream.is_none()
    }

    /// Return the last transaction status reported by PostgreSQL.
    /// Returns `None` if the local connection is closed.
    pub fn transaction_status(&self) -> Option<PostgresTransactionStatus> {
        self.database
            .stream
            .as_ref()
            .map(|_| self.database.transaction_status)
    }

    #[cfg(feature = "postgres-deadpool")]
    pub(crate) async fn reset_session(&mut self) -> Result<(), Error> {
        drop(self.query("DISCARD ALL", &[], &[]).await?);
        self.database.has_prepared = false;
        Ok(())
    }

    /// Execute one SQL statement with columns declared in result order.
    pub async fn query<'schema>(
        &mut self,
        sql: &str,
        params: &[Param<'_>],
        columns: &'schema [ColumnType],
    ) -> Result<PooledResponse<'schema>, Error> {
        self.query_layout(sql, params, ResultLayout::Declared(columns))
            .await
    }

    /// Execute one SQL statement and read the result shape from the wire.
    pub async fn query_raw<'schema>(
        &mut self,
        sql: &str,
        params: &[Param<'_>],
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<PooledResponse<'schema>, Error> {
        self.query_layout(sql, params, ResultLayout::Postgres(formats.into()))
            .await
    }

    async fn query_layout<'schema>(
        &mut self,
        sql: &str,
        params: &[Param<'_>],
        layout: ResultLayout<'schema>,
    ) -> Result<PooledResponse<'schema>, Error> {
        let message = query_message(sql, params, layout)?;
        let (lease, range) = self
            .exchange(Phase::ParseQuery, layout.expected_count(), message)
            .await?;
        Ok(PooledResponse::new(lease, range, layout))
    }

    /// Prepare a statement for repeated execution with a declared result layout.
    pub async fn prepare<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        columns: &'schema [ColumnType],
    ) -> Result<PooledPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_layout(sql, parameter_types, ResultLayout::Declared(columns))
            .await
    }

    /// Prepare a statement that reads its result shape from the wire.
    pub async fn prepare_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<PooledPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_layout(sql, parameter_types, ResultLayout::Postgres(formats.into()))
            .await
    }

    async fn prepare_layout<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        layout: ResultLayout<'schema>,
    ) -> Result<PooledPostgresStatement<'conn, 'schema, S>, Error> {
        let (phase, message) = prepare_message(sql, parameter_types, self.database.has_prepared)?;
        self.exchange(phase, None, message).await?;
        self.database.has_prepared = true;
        Ok(PooledPostgresStatement {
            connection: self,
            parameter_types,
            layout,
        })
    }

    async fn exchange<'message>(
        &mut self,
        phase: Phase,
        column_count: Option<usize>,
        message: impl Iterator<Item = Part<'message>>,
    ) -> Result<(BufferLease, Range<usize>), Error> {
        if self.is_closed() {
            return Err(Error::Protocol("PostgreSQL connection is closed"));
        }
        let mut lease = self.buffers.acquire()?;
        let buffer = &mut lease.buffer;
        let pending = self.read_ahead.len();
        if pending > buffer.len() {
            buffer.try_reserve(pending - buffer.len())?;
            buffer.resize(pending, 0);
        }
        buffer[..pending].copy_from_slice(&self.read_ahead);
        self.database.unread = 0..pending;

        let result = self
            .database
            .exchange(buffer, phase, column_count, message)
            .await;
        self.save_read_ahead(buffer)?;
        Ok((lease, result?))
    }

    fn save_read_ahead(&mut self, buffer: &[u8]) -> Result<(), Error> {
        let unread = mem::take(&mut self.database.unread);
        self.read_ahead.clear();
        // Bytes after ReadyForQuery belong to this socket, even if the last
        // exchange returned a server error. Keep this tail across buffer swaps.
        if !self.is_closed() && !unread.is_empty() {
            if let Err(error) = self.read_ahead.try_reserve(unread.len()) {
                self.database.stream = None;
                return Err(error.into());
            }
            self.read_ahead.extend_from_slice(&buffer[unread]);
        }
        Ok(())
    }
}

/// A prepared statement that uses a fresh buffer lease for each execution.
#[must_use]
pub struct PooledPostgresStatement<'conn, 'schema, S> {
    connection: &'conn mut PooledPostgresConnection<S>,
    parameter_types: &'schema [ParamType],
    layout: ResultLayout<'schema>,
}

impl<'schema, S: AsyncRead + AsyncWrite + Unpin> PooledPostgresStatement<'_, 'schema, S> {
    /// Execute the statement with fresh parameters and return an owning response.
    pub async fn query(&mut self, params: &[Param<'_>]) -> Result<PooledResponse<'schema>, Error> {
        validate_parameters(self.parameter_types, params)?;
        let message = encode::execute(params, self.layout)?;
        let (lease, range) = self
            .connection
            .exchange(Phase::Bind, self.layout.expected_count(), message)
            .await?;
        Ok(PooledResponse::new(lease, range, self.layout))
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, poll_fn};
    use std::task::Poll;

    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    use super::*;
    use crate::{Field, PostgresFormat};

    const READY: &[u8] = b"Z\0\0\0\x05I";
    const PARSED: &[u8] = b"1\0\0\0\x04";
    const BOUND: &[u8] = b"2\0\0\0\x04";
    const COMMAND: &[u8] = b"C\0\0\0\rSELECT 1\0";
    const NOTICE: &[u8] = b"N\0\0\0\x05\0";

    fn connection(
        stream: DuplexStream,
        buffers: BufferPool,
    ) -> PooledPostgresConnection<DuplexStream> {
        PooledPostgresConnection::from_connected(
            Database {
                stream: Some(stream),
                unread: 0..0,
                has_prepared: false,
                transaction_status: PostgresTransactionStatus::Idle,
            },
            buffers,
            &[],
        )
        .unwrap()
    }

    async fn expect_request(server: &mut DuplexStream, tags: &[u8]) {
        let mut discard = [0; 64];
        for &tag in tags {
            assert_eq!(server.read_u8().await.unwrap(), tag);
            let length = server.read_u32().await.unwrap() as usize - 4;
            server.read_exact(&mut discard[..length]).await.unwrap();
        }
    }

    async fn send_row(server: &mut DuplexStream, value: i64, prefix: &[u8], suffix: &[u8]) {
        let mut stream = [prefix, b"D\0\0\0\x12\0\x01\0\0\0\x08"].concat();
        stream.extend_from_slice(&value.to_be_bytes());
        stream.extend_from_slice(COMMAND);
        stream.extend_from_slice(READY);
        stream.extend_from_slice(suffix);
        server.write_all(&stream).await.unwrap();
    }

    fn field<'a>(response: &'a PooledResponse<'_>) -> Field<'a> {
        response
            .rows()
            .next()
            .unwrap()
            .fields()
            .next()
            .unwrap()
            .unwrap()
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    #[test]
    fn results_survive_buffer_swaps_and_keep_socket_read_ahead() {
        runtime().block_on(async {
            let (client, mut server) = duplex(2048);
            let mut database = connection(client, BufferPool::new(2, 256));
            let server = tokio::spawn(async move {
                let direct = [PARSED, BOUND].concat();
                expect_request(&mut server, b"PBES").await;
                send_row(&mut server, 11, &direct, &NOTICE[..2]).await;
                expect_request(&mut server, b"PBES").await;
                let with_notice = [&NOTICE[2..], direct.as_slice()].concat();
                send_row(&mut server, 22, &with_notice, &[]).await;
                expect_request(&mut server, b"PBES").await;
                send_row(&mut server, 33, &direct, &[]).await;
                expect_request(&mut server, b"PS").await;
                server.write_all(&[PARSED, READY].concat()).await.unwrap();
                expect_request(&mut server, b"BES").await;
                send_row(&mut server, 44, BOUND, &[]).await;
                expect_request(&mut server, b"BES").await;
                send_row(&mut server, 55, BOUND, &[]).await;
            });

            let format = PostgresFormat::Binary;
            let first = database.query_raw("SELECT 11", &[], format).await.unwrap();
            let first_field = field(&first);
            let first_address = first_field.as_bytes().unwrap().as_ptr();
            assert_eq!(database.read_ahead, &NOTICE[..2]);
            let second = database.query_raw("SELECT 22", &[], format).await.unwrap();
            assert_eq!(i64::try_from(first_field).unwrap(), 11);
            assert_eq!(i64::try_from(field(&second)).unwrap(), 22);
            assert_ne!(first_address, field(&second).as_bytes().unwrap().as_ptr());
            drop(first);

            let third = database.query_raw("SELECT 33", &[], format).await.unwrap();
            assert_eq!(field(&third).as_bytes().unwrap().as_ptr(), first_address);
            assert_eq!(i64::try_from(field(&third)).unwrap(), 33);
            let mut statement = database
                .prepare_raw("SELECT $1", &[ParamType::BigInt], format)
                .await
                .unwrap();
            let fourth = statement.query(&[Param::I64(44)]).await.unwrap();
            let fifth = statement.query(&[Param::I64(55)]).await.unwrap();
            drop(database);
            assert_eq!(i64::try_from(field(&second)).unwrap(), 22);
            assert_eq!(i64::try_from(field(&fourth)).unwrap(), 44);
            assert_eq!(i64::try_from(field(&fifth)).unwrap(), 55);
            server.await.unwrap();
        });
    }

    #[test]
    fn cancellation_returns_the_lease_and_closes_the_connection() {
        runtime().block_on(async {
            let (client, _server) = duplex(1024);
            let buffers = BufferPool::new(1, 256);
            let storage = buffers.acquire().unwrap().buffer.as_ptr();
            let mut database = connection(client, buffers.clone());
            {
                let mut query =
                    std::pin::pin!(database.query_raw("SELECT 1", &[], PostgresFormat::Binary));
                poll_fn(|context| {
                    assert!(query.as_mut().poll(context).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            assert!(database.is_closed());
            assert_eq!(database.transaction_status(), None);
            assert_eq!(buffers.acquire().unwrap().buffer.as_ptr(), storage);
        });
    }

    #[cfg(feature = "postgres-deadpool")]
    #[test]
    fn deadpool_fast_checkout_needs_no_server_response() {
        use std::future::ready;
        use std::sync::Mutex;
        use std::time::Duration;

        use ::deadpool::managed::{Object, Pool};

        use crate::deadpool::PostgresManager;

        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let (client, mut server) = duplex(1024);
                let database = Mutex::new(Some(connection(client, BufferPool::new(1, 256))));
                let manager = PostgresManager::new(move || {
                    ready(
                        database
                            .lock()
                            .unwrap()
                            .take()
                            .ok_or(Error::Protocol("test factory has only one connection")),
                    )
                });
                let pool = Pool::builder(manager).max_size(1).build().unwrap();
                let id = Object::id(&pool.get().await.unwrap());

                // The peer stays open but never responds to a recycle request.
                let checkout = tokio::time::timeout(Duration::from_secs(1), pool.get())
                    .await
                    .expect("fast recycle waited for the server")
                    .unwrap();
                assert_eq!(Object::id(&checkout), id);

                let mut read = std::pin::pin!(server.read_u8());
                poll_fn(|cx| {
                    assert!(read.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
            });
    }
}
