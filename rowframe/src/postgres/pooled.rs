use std::num::NonZeroU32;
use std::ops::Range;
#[cfg(unix)]
use std::path::Path;

use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpStream, ToSocketAddrs};
#[cfg(feature = "postgres-async-tls")]
use tokio_rustls::client::TlsStream;

use super::asynchronous::{AsyncPostgresConnection, Database};
use super::batches::{BatchBuffer, PostgresRowBatches};
use super::buffer_pool::{BufferLease, ConnectionBufferCache};
use super::encode::{self, Part};
use super::param::Parameters;
use super::receive::{ExchangeOutput, Phase, PostgresTransactionStatus, ResultMode};
use super::statement_cache::CachedRequest;
#[cfg(feature = "postgres-async-tls")]
use super::tls::PostgresTlsConfig;
use super::transaction::private::Session;
use super::transaction_control::BEGIN_COMMAND_LEN;
use super::{
    BufferPool, ExecuteResult, PooledResponse, PostgresCredentials, PostgresFormat,
    PostgresFormats, PostgresStartupOptions,
};
use super::{ParamType, ToSql};
use super::{Transaction, TransactionConnection, TransactionOptions};
use super::{prepare_message, query_message};
use crate::{Error, FromSql, Response, RowSource, Rows, projection};

/// A Tokio PostgreSQL connection with its own receive buffer.
///
/// The connection reuses its buffer until a response takes it with
/// [`PooledResponseRef::take_buffer`]. When the response drops, its storage
/// can return to this connection under the limits set by [`BufferPool`] when
/// the `postgres-buffer-pool` feature is enabled.
/// A dropped in-flight exchange closes the connection.
///
/// # Retain one result across another query
///
/// [`Self::query`] lends the active buffer. Use [`PooledResponseRef::take_buffer`]
/// only for results that must stay alive while the connection is reused.
/// The next exchange will acquire a replacement buffer if needed.
///
/// ```no_run
/// use rowframe::{Error, postgres::PooledPostgresConnection};
///
/// # async fn read(db: &mut PooledPostgresConnection<tokio::net::TcpStream>) -> Result<(), Error> {
/// let first = db.query("SELECT 'first'::text", &[]).await?.take_buffer()?;
/// let next: i64 = db.query_scalar("SELECT 2::bigint", &[]).await?;
/// let row = first.rows().next().unwrap();
/// let label: &str = row.fields().decode_next()?;
/// assert_eq!((label, next), ("first", 2));
/// # Ok(())
/// # }
/// ```
///
/// The buffer cache and a pool of physical connections have separate
/// lifetimes. The `postgres-deadpool` feature adds the latter.
#[must_use]
pub struct PooledPostgresConnection<S> {
    pub(super) database: Database<S>,
    receive: ReceiveBuffers,
    parameter_buffer: Vec<u8>,
}

pub(super) struct ReceiveBuffers {
    cache: ConnectionBufferCache,
    lease: Option<BufferLease>,
    read_ahead: Vec<u8>,
}

impl PooledPostgresConnection<TcpStream> {
    /// Connect over plain TCP and acquire result buffers from `buffers`.
    pub async fn connect_tcp(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        buffers: BufferPool,
    ) -> Result<Self, Error> {
        Self::connect_tcp_with_options(
            addr,
            credentials,
            PostgresStartupOptions::default(),
            buffers,
        )
        .await
    }

    /// Connect over plain TCP with optional PostgreSQL startup settings.
    pub async fn connect_tcp_with_options(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
        buffers: BufferPool,
    ) -> Result<Self, Error> {
        let cache = buffers.for_connection();
        let mut lease = cache.allocate()?;
        let db = AsyncPostgresConnection::connect_tcp_with_options(
            addr,
            credentials,
            options,
            &mut lease.buffer,
        )
        .await?;
        Ok(Self::from_connected(db.database, cache, lease))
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
        Self::connect_unix_with_options(
            path,
            credentials,
            PostgresStartupOptions::default(),
            buffers,
        )
        .await
    }

    /// Connect over a Unix-domain socket with optional PostgreSQL startup settings.
    pub async fn connect_unix_with_options(
        path: impl AsRef<Path>,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
        buffers: BufferPool,
    ) -> Result<Self, Error> {
        let cache = buffers.for_connection();
        let mut lease = cache.allocate()?;
        let db = AsyncPostgresConnection::connect_unix_with_options(
            path,
            credentials,
            options,
            &mut lease.buffer,
        )
        .await?;
        Ok(Self::from_connected(db.database, cache, lease))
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
        Self::connect_tls_with_options(
            addr,
            server_name,
            credentials,
            PostgresStartupOptions::default(),
            tls_config,
            buffers,
        )
        .await
    }

    /// Connect over verified TLS with optional PostgreSQL startup settings.
    pub async fn connect_tls_with_options(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
        tls_config: &PostgresTlsConfig,
        buffers: BufferPool,
    ) -> Result<Self, Error> {
        let cache = buffers.for_connection();
        let mut lease = cache.allocate()?;
        let db = AsyncPostgresConnection::connect_tls_with_options(
            addr,
            server_name,
            credentials,
            options,
            tls_config,
            &mut lease.buffer,
        )
        .await?;
        Ok(Self::from_connected(db.database, cache, lease))
    }
}

impl<S> PooledPostgresConnection<S> {
    /// Wrap the connected stream while retaining session state and result buffers.
    ///
    /// The wrapper must continue reading and writing the same PostgreSQL session.
    /// A closed connection stays closed and does not call `map`.
    pub fn map_stream<T>(self, map: impl FnOnce(S) -> T) -> PooledPostgresConnection<T> {
        let Self {
            database,
            receive,
            parameter_buffer,
        } = self;
        PooledPostgresConnection {
            database: database.map_stream(map),
            receive,
            parameter_buffer,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> PooledPostgresConnection<S> {
    /// Begin a transaction that exclusively borrows this connection.
    pub async fn begin(&mut self) -> Result<Transaction<'_, Self>, Error> {
        Transaction::start(self, "BEGIN").await
    }

    /// Begin a transaction with explicit isolation or access settings.
    pub async fn begin_with(
        &mut self,
        options: TransactionOptions,
    ) -> Result<Transaction<'_, Self>, Error> {
        let mut buffer = [0; BEGIN_COMMAND_LEN];
        Transaction::start(self, options.begin_sql(&mut buffer)).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> TransactionConnection
    for PooledPostgresConnection<S>
{
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Session for PooledPostgresConnection<S> {
    fn status(&self) -> Option<PostgresTransactionStatus> {
        self.transaction_status()
    }

    fn discard(&mut self) {
        self.database.discard();
        self.receive.discard();
    }

    async fn execute_control(&mut self, sql: &str) -> Result<super::ExecuteResult, Error> {
        self.execute(sql, &[]).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> PooledPostgresConnection<S> {
    pub(super) fn from_connected(
        database: Database<S>,
        cache: ConnectionBufferCache,
        lease: BufferLease,
    ) -> Self {
        Self {
            database,
            receive: ReceiveBuffers {
                cache,
                lease: Some(lease),
                read_ahead: Vec::new(),
            },
            parameter_buffer: Vec::new(),
        }
    }

    /// Return whether the local connection has already been closed.
    pub fn is_closed(&self) -> bool {
        self.database.status().is_none()
    }

    /// Return the last transaction status reported by PostgreSQL.
    /// Returns `None` if the local connection is closed.
    pub fn transaction_status(&self) -> Option<PostgresTransactionStatus> {
        self.database.status()
    }

    #[cfg(feature = "postgres-deadpool")]
    pub(super) async fn verify_connection(&mut self) -> Result<(), Error> {
        self.receive
            .exchange(
                &mut self.database,
                Phase::Ready,
                ResultMode::Discard,
                encode::sync(),
            )
            .await?;
        Ok(())
    }

    #[cfg(feature = "postgres-deadpool")]
    pub(crate) async fn reset_session(&mut self) -> Result<(), Error> {
        self.execute("DISCARD ALL", &[]).await?;
        Ok(())
    }

    /// Submit all queued statements and return one outcome per statement in order.
    ///
    /// Each result borrows this connection. Inspect each item for server errors.
    /// All responses are drained before success, including those following a SQL
    /// error. Cancellation or a broken exchange closes the session. Once sending
    /// starts the queue is consumed, even if the outcome is uncertain.
    pub async fn pipeline<'a>(
        &'a mut self,
        requests: &'a mut super::PostgresPipeline,
    ) -> Result<super::PipelineResults<'a>, Error> {
        self.receive
            .prepare_batch_buffer(&mut self.database.unread)?;
        requests
            .run(&mut self.database, self.receive.active_buffer())
            .await
    }

    /// Execute one SQL statement with all result fields in binary format.
    pub async fn query(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<PooledResponseRef<'_, 'static>, Error> {
        self.query_raw(sql, params, PostgresFormat::Binary).await
    }

    /// Execute a query and decode exactly one row with one column into an owned value.
    pub async fn query_scalar<T: for<'row> FromSql<'row>>(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<T, Error> {
        projection::scalar(self.query(sql, params).await?.rows())
    }

    /// Decode one column from at most one row. The outer option represents
    /// row presence. Choose an optional value type to decode SQL NULL.
    pub async fn query_scalar_optional<T: for<'row> FromSql<'row>>(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<T>, Error> {
        projection::optional_scalar(self.query(sql, params).await?.rows())
    }

    /// Execute one SQL statement and fetch its binary results in borrowed batches.
    ///
    /// The returned reader owns the active query and already has its first batch.
    /// Each batch has at most `batch_size` rows and reuses the receive buffer.
    /// `batch_size` must fit in a PostgreSQL signed 32-bit row limit.
    pub async fn query_batches(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        batch_size: NonZeroU32,
    ) -> Result<PostgresRowBatches<'_, S>, Error> {
        self.query_batches_with_formats(sql, params, PostgresFormat::Binary.into(), batch_size)
            .await
    }

    /// Execute one SQL statement and fetch its results in borrowed batches.
    ///
    /// The returned reader owns the active query and already has its first batch.
    /// Each batch has at most `batch_size` rows and retains the supplied wire formats.
    /// `batch_size` must fit in a PostgreSQL signed 32-bit row limit.
    pub async fn query_batches_with_formats(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        formats: PostgresFormats<'static>,
        batch_size: NonZeroU32,
    ) -> Result<PostgresRowBatches<'_, S>, Error> {
        PostgresRowBatches::start(
            &mut self.database,
            BatchBuffer::Pooled(&mut self.receive),
            &mut self.parameter_buffer,
            sql,
            params,
            batch_size,
            formats,
        )
        .await
    }

    /// Execute one SQL statement and read the result shape from the wire.
    pub async fn query_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<PooledResponseRef<'conn, 'schema>, Error> {
        let formats = formats.into();
        let output = self
            .run(
                sql,
                params,
                formats,
                ResultMode::Rows(formats.expected_count()),
            )
            .await?;
        Ok(self.response(output.rows, formats))
    }

    /// Execute one SQL statement and return the row count reported by PostgreSQL.
    pub async fn execute(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<ExecuteResult, Error> {
        self.run(
            sql,
            params,
            PostgresFormat::Binary.into(),
            ResultMode::Command,
        )
        .await?
        .command()
    }

    /// Execute a SQL script using PostgreSQL's simple query protocol.
    ///
    /// PostgreSQL parses the statement boundaries. Bind parameters are unavailable
    /// and any returned rows are discarded. A server error is returned after the
    /// connection is synchronized. Dropping an in-flight call closes the connection.
    pub async fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        let parts = encode::simple_query(sql)?;
        self.receive
            .exchange(
                &mut self.database,
                Phase::SimpleQuery { completed: false },
                ResultMode::Discard,
                parts,
            )
            .await?;
        Ok(())
    }

    /// Execute static SQL with binary results, reusing a prepared statement on this connection.
    ///
    /// The cache holds up to 32 statements, each identified by its SQL and parameter OIDs.
    /// New entries are prepared outside transactions. Values with an unspecified OID
    /// use an unnamed statement. The `rowframe_cache_` prefix is reserved for cache names.
    /// PostgreSQL errors are returned without replaying the statement.
    pub async fn query_cached(
        &mut self,
        sql: &'static str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<PooledResponseRef<'_, 'static>, Error> {
        let output = self
            .run_cached(
                sql,
                params,
                PostgresFormat::Binary.into(),
                ResultMode::Rows(None),
            )
            .await?;
        Ok(self.response(output.rows, PostgresFormat::Binary.into()))
    }

    /// Execute cached SQL with a wire format for each result column.
    /// Some extension types, including PostGIS bounding boxes, need text format.
    pub async fn query_cached_with_formats<'conn, 'schema>(
        &'conn mut self,
        sql: &'static str,
        params: &[&(dyn ToSql + Sync)],
        formats: PostgresFormats<'schema>,
    ) -> Result<PooledResponseRef<'conn, 'schema>, Error> {
        let output = self
            .run_cached(
                sql,
                params,
                formats,
                ResultMode::Rows(formats.expected_count()),
            )
            .await?;
        Ok(self.response(output.rows, formats))
    }

    /// Execute static SQL through the prepared statement cache and return the affected row count.
    pub async fn execute_cached(
        &mut self,
        sql: &'static str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<ExecuteResult, Error> {
        self.run_cached(
            sql,
            params,
            PostgresFormat::Binary.into(),
            ResultMode::Command,
        )
        .await?
        .command()
    }

    super::typed_query::typed_queries!(PooledResponse<'static>, take_buffer);

    async fn run_cached(
        &mut self,
        sql: &'static str,
        params: &[&(dyn ToSql + Sync)],
        formats: PostgresFormats<'_>,
        mode: ResultMode,
    ) -> Result<ExchangeOutput, Error> {
        let params = Parameters::new(params, None, &mut self.parameter_buffer)?;
        let database = &mut self.database;
        let CachedRequest {
            pending,
            phase,
            mut message,
        } = database.statement_cache.request(
            sql,
            params.as_slice(),
            &self.parameter_buffer,
            formats,
            database.transaction_status,
        )?;
        let output = self
            .receive
            .exchange(database, phase, mode, &mut message)
            .await?;
        database
            .statement_cache
            .complete(pending, &output, database.transaction_status);
        Ok(output)
    }

    async fn run(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        formats: PostgresFormats<'_>,
        mode: ResultMode,
    ) -> Result<ExchangeOutput, Error> {
        let params = Parameters::new(params, None, &mut self.parameter_buffer)?;
        let mut message = query_message(sql, params.as_slice(), &self.parameter_buffer, formats)?;
        self.receive
            .exchange(&mut self.database, Phase::ParseQuery, mode, &mut message)
            .await
    }

    /// Prepare a statement with server-inferred parameter types and binary results.
    ///
    /// Binary bind values must match the types inferred by PostgreSQL.
    pub async fn prepare(
        &mut self,
        sql: &str,
    ) -> Result<PooledPostgresStatement<'_, 'static, S>, Error> {
        self.prepare_raw(sql, PostgresFormat::Binary).await
    }

    /// Prepare a statement with explicit parameter types and binary results.
    pub async fn prepare_typed<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
    ) -> Result<PooledPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_typed_raw(sql, parameter_types, PostgresFormat::Binary)
            .await
    }

    /// Prepare with server-inferred parameter types and the supplied result formats.
    ///
    /// Binary bind values must match the types inferred by PostgreSQL.
    pub async fn prepare_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<PooledPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_statement(sql, None, formats.into()).await
    }

    /// Prepare with explicit parameter types and the supplied result formats.
    pub async fn prepare_typed_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<PooledPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_statement(sql, Some(parameter_types), formats.into())
            .await
    }

    async fn prepare_statement<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: Option<&'schema [ParamType]>,
        formats: PostgresFormats<'schema>,
    ) -> Result<PooledPostgresStatement<'conn, 'schema, S>, Error> {
        let (phase, mut message) = prepare_message(
            sql,
            parameter_types.unwrap_or_default(),
            self.database.has_prepared,
        )?;
        self.receive
            .exchange(
                &mut self.database,
                phase,
                ResultMode::Rows(None),
                &mut message,
            )
            .await?;
        self.database.has_prepared = true;
        Ok(PooledPostgresStatement {
            connection: self,
            parameter_types,
            formats,
        })
    }

    fn response<'schema>(
        &mut self,
        range: Range<usize>,
        formats: PostgresFormats<'schema>,
    ) -> PooledResponseRef<'_, 'schema> {
        PooledResponseRef {
            lease: &mut self.receive.lease,
            unread: &mut self.database.unread,
            read_ahead: &mut self.receive.read_ahead,
            range,
            formats,
        }
    }
}

impl ReceiveBuffers {
    pub(super) fn discard(&mut self) {
        #[cfg(feature = "postgres-buffer-pool")]
        self.cache.close();
        self.lease = None;
        self.read_ahead.clear();
    }

    pub(super) fn prepare_batch_buffer(&mut self, unread: &mut Range<usize>) -> Result<(), Error> {
        if self.lease.is_none() {
            self.lease = Some(self.acquire_buffer(unread)?);
        }
        Ok(())
    }

    pub(super) fn active_buffer(&mut self) -> &mut Vec<u8> {
        &mut self
            .lease
            .as_mut()
            .expect("batch reader has a buffer")
            .buffer
    }

    async fn exchange<'message>(
        &mut self,
        database: &mut Database<impl AsyncRead + AsyncWrite + Unpin>,
        phase: Phase,
        mode: ResultMode,
        message: impl Iterator<Item = Part<'message>>,
    ) -> Result<ExchangeOutput, Error> {
        if database.stream.is_none() {
            return Err(Error::Protocol("PostgreSQL connection is closed"));
        }
        // Keep the lease in the future so cancellation releases its buffer.
        let mut lease = match self.lease.take() {
            Some(lease) => lease,
            None => self.acquire_buffer(&mut database.unread)?,
        };
        let result = database
            .exchange(&mut lease.buffer, phase, mode, message)
            .await;
        if database.stream.is_some() {
            self.lease = Some(lease);
            return result;
        }
        #[cfg(feature = "postgres-buffer-pool")]
        self.cache.close();
        result
    }

    fn acquire_buffer(&mut self, unread: &mut Range<usize>) -> Result<BufferLease, Error> {
        let mut lease = self.cache.acquire()?;
        let buffer = &mut lease.buffer;
        let pending = self.read_ahead.len();
        if pending > buffer.len() {
            buffer.try_reserve(pending - buffer.len())?;
            buffer.resize(pending, 0);
        }
        buffer[..pending].copy_from_slice(&self.read_ahead);
        self.read_ahead.clear();
        *unread = 0..pending;
        Ok(lease)
    }
}

/// A query result that borrows a pooled connection's receive buffer.
///
/// Call [`Self::take_buffer`] to retain the result across queries or pass it
/// independently of the connection.
#[must_use]
pub struct PooledResponseRef<'conn, 'schema> {
    lease: &'conn mut Option<BufferLease>,
    unread: &'conn mut Range<usize>,
    read_ahead: &'conn mut Vec<u8>,
    range: Range<usize>,
    formats: PostgresFormats<'schema>,
}

impl<'schema> PooledResponseRef<'_, 'schema> {
    /// Iterates over the rows in response order.
    pub fn rows(&self) -> Rows<'_> {
        let lease = self.lease.as_ref().expect("query response has a buffer");
        Response::new(&lease.buffer[self.range.clone()], self.formats).rows()
    }

    /// Count the rows on demand without reading their fields.
    pub fn row_count(&self) -> usize {
        self.rows().count()
    }

    /// Transfers the receive buffer into a result that can outlive the connection.
    ///
    /// An empty result leaves the buffer and any unread bytes on the connection.
    /// Row bytes stay in their original allocation. If PostgreSQL bytes were read
    /// past the end of the response, they are saved for the next exchange. If
    /// reserving space for those bytes fails, the connection keeps its buffer.
    pub fn take_buffer(self) -> Result<PooledResponse<'schema>, Error> {
        if self.range.is_empty() {
            return Ok(PooledResponse::empty(self.formats));
        }
        let lease = self.lease.as_ref().expect("query response has a buffer");
        let unread = &lease.buffer[self.unread.clone()];
        self.read_ahead.try_reserve(unread.len())?;
        self.read_ahead.extend_from_slice(unread);
        *self.unread = 0..0;
        let lease = self.lease.take().expect("query response has a buffer");
        Ok(PooledResponse::new(lease, self.range, self.formats))
    }
}

impl RowSource for PooledResponseRef<'_, '_> {
    fn rows(&self) -> Rows<'_> {
        PooledResponseRef::rows(self)
    }
}

/// A prepared statement that reuses the connection's buffer across executions.
#[must_use]
pub struct PooledPostgresStatement<'conn, 'schema, S> {
    connection: &'conn mut PooledPostgresConnection<S>,
    parameter_types: Option<&'schema [ParamType]>,
    formats: PostgresFormats<'schema>,
}

impl<'schema, S: AsyncRead + AsyncWrite + Unpin> PooledPostgresStatement<'_, 'schema, S> {
    /// Pipeline parameter sets for this prepared statement in iterator order.
    ///
    /// Pass an empty reusable queue. All sets are encoded before any are sent.
    /// A local binding error leaves the statement usable. Server errors appear
    /// in the returned iterator, and cancellation during I/O closes the session.
    /// Results use the statement's configured field formats.
    ///
    /// ```no_run
    /// use rowframe::{Error, postgres::{PooledPostgresConnection, PostgresPipeline}};
    /// # async fn run(db: &mut PooledPostgresConnection<tokio::net::TcpStream>) -> Result<(), Error> {
    /// let mut stmt = db.prepare("SELECT $1::bigint + 1").await?;
    /// let mut queue = PostgresPipeline::new();
    /// let ids = [10_i64, 20];
    /// for reply in stmt.pipeline(&mut queue, ids.iter().map(|id| [id])).await? {
    ///     let value: i64 = reply?.rows().next().unwrap().fields().decode_next()?;
    ///     println!("{value}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub async fn pipeline<'a, 'p, P: ToSql + Sync + ?Sized + 'p, const N: usize>(
        &'a mut self,
        queue: &'a mut super::PostgresPipeline,
        params: impl IntoIterator<Item = [&'p P; N]>,
    ) -> Result<super::PipelineResults<'a>, Error> {
        let count = queue.bind_many(params, self.parameter_types, self.formats)?;
        let db = &mut *self.connection;
        db.receive.prepare_batch_buffer(&mut db.database.unread)?;
        queue
            .submit(
                &mut db.database,
                db.receive.active_buffer(),
                count,
                Phase::Bind,
                self.formats,
            )
            .await
    }

    /// Execute the statement with fresh parameters and borrow the result buffer.
    pub async fn query(
        &mut self,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<PooledResponseRef<'_, 'schema>, Error> {
        let output = self
            .run(
                params,
                self.formats,
                ResultMode::Rows(self.formats.expected_count()),
            )
            .await?;
        Ok(self.connection.response(output.rows, self.formats))
    }

    /// Decode exactly one result row with one column into an owned value.
    pub async fn query_scalar<T: for<'row> FromSql<'row>>(
        &mut self,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<T, Error> {
        projection::scalar(self.query(params).await?.rows())
    }

    /// Decode one column from at most one row. The outer option represents
    /// row presence. Choose an optional value type to decode SQL NULL.
    pub async fn query_scalar_optional<T: for<'row> FromSql<'row>>(
        &mut self,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<T>, Error> {
        projection::optional_scalar(self.query(params).await?.rows())
    }

    /// Execute the statement and return the row count reported by PostgreSQL.
    pub async fn execute(
        &mut self,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<ExecuteResult, Error> {
        self.run(params, PostgresFormat::Binary.into(), ResultMode::Command)
            .await?
            .command()
    }

    async fn run(
        &mut self,
        params: &[&(dyn ToSql + Sync)],
        formats: PostgresFormats<'_>,
        mode: ResultMode,
    ) -> Result<ExchangeOutput, Error> {
        let connection = &mut self.connection;
        let params = Parameters::new(
            params,
            self.parameter_types,
            &mut connection.parameter_buffer,
        )?;
        let mut message =
            encode::execute(params.as_slice(), &connection.parameter_buffer, formats)?;
        connection
            .receive
            .exchange(&mut connection.database, Phase::Bind, mode, &mut message)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, poll_fn};
    use std::task::Poll;

    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    use super::PostgresFormat;
    use super::*;
    use crate::{Field, FromRow, Row};

    const READY: &[u8] = b"Z\0\0\0\x05I";
    const PARSED: &[u8] = b"1\0\0\0\x04";
    const BOUND: &[u8] = b"2\0\0\0\x04";
    const COMMAND: &[u8] = b"C\0\0\0\rSELECT 1\0";
    const NOTICE: &[u8] = b"N\0\0\0\x05\0";
    const BEGUN: &[u8] = b"C\0\0\0\x0aBEGIN\0Z\0\0\0\x05T";
    const ROLLED_BACK: &[u8] = b"C\0\0\0\x0dROLLBACK\0Z\0\0\0\x05I";

    fn connection(
        stream: DuplexStream,
        buffers: BufferPool,
    ) -> PooledPostgresConnection<DuplexStream> {
        let cache = buffers.for_connection();
        let lease = cache.allocate().unwrap();
        PooledPostgresConnection::from_connected(
            Database::new(stream, 0..0, PostgresTransactionStatus::Idle),
            cache,
            lease,
        )
    }

    async fn expect_request(server: &mut DuplexStream, tags: &[u8]) {
        let mut buffer = [0; 64];
        for &tag in tags {
            read_request(server, tag, &mut buffer).await;
        }
    }

    async fn read_request<'a>(
        server: &mut DuplexStream,
        tag: u8,
        buffer: &'a mut [u8],
    ) -> &'a [u8] {
        assert_eq!(server.read_u8().await.unwrap(), tag);
        let length = server.read_u32().await.unwrap() as usize - 4;
        server.read_exact(&mut buffer[..length]).await.unwrap();
        &buffer[..length]
    }

    async fn expect_control(server: &mut DuplexStream, sql: &str) {
        let mut parse = [0; 64];
        let payload = read_request(server, b'P', &mut parse).await;
        assert_eq!(payload, [b"\0", sql.as_bytes(), b"\0\0\0"].concat());
        expect_request(server, b"BES").await;
    }

    async fn control_reply(server: &mut DuplexStream, sql: &str, reply: &[u8]) {
        expect_control(server, sql).await;
        server
            .write_all(&[PARSED, BOUND, reply].concat())
            .await
            .unwrap();
    }

    async fn send_row(server: &mut DuplexStream, value: i64, prefix: &[u8], suffix: &[u8]) {
        let mut stream = [prefix, b"D\0\0\0\x12\0\x01\0\0\0\x08"].concat();
        stream.extend_from_slice(&value.to_be_bytes());
        stream.extend_from_slice(COMMAND);
        stream.extend_from_slice(READY);
        stream.extend_from_slice(suffix);
        server.write_all(&stream).await.unwrap();
    }

    fn field(mut rows: Rows<'_>) -> Field<'_> {
        rows.next().unwrap().fields().next().unwrap().unwrap()
    }

    struct WireNumber;

    impl FromRow for WireNumber {
        type Output<'row> = &'row [u8; 8];

        fn from_row<'row>(row: Row<'row>) -> Result<Self::Output<'row>, Error> {
            row.fields()
                .next()
                .ok_or(Error::Protocol("missing number"))??
                .try_into()
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    #[test]
    fn batch_execution_discards_rows_without_retaining_the_full_result() {
        const SQL: &str = "SELECT generate_series(1, 512); SELECT 1;";
        const DESCRIPTION: &[u8] =
            b"T\0\0\0\x1a\0\x01x\0\0\0\0\0\0\0\0\0\0\x19\xff\xff\xff\xff\xff\xff\0\0";
        const ROW: &[u8] = b"D\0\0\0\x0b\0\x01\0\0\0\x011";

        runtime().block_on(async {
            let (client, mut server) = duplex(128);
            let mut database = connection(client, BufferPool::new(1, 64));
            let initial_capacity = database.receive.lease.as_ref().unwrap().buffer.capacity();
            let server = tokio::spawn(async move {
                assert_eq!(
                    read_request(&mut server, b'Q', &mut [0; 64]).await,
                    [SQL.as_bytes(), b"\0"].concat()
                );
                server.write_all(DESCRIPTION).await.unwrap();
                for _ in 0..512 {
                    server.write_all(ROW).await.unwrap();
                }
                server.write_all(b"C\0\0\0\x0fSELECT 512\0").await.unwrap();
                server.write_all(DESCRIPTION).await.unwrap();
                server.write_all(ROW).await.unwrap();
                server.write_all(COMMAND).await.unwrap();
                server.write_all(READY).await.unwrap();
                expect_request(&mut server, b"PBES").await;
                send_row(&mut server, 42, &[PARSED, BOUND].concat(), &[]).await;
            });

            database.batch_execute(SQL).await.unwrap();
            assert_eq!(
                database.receive.lease.as_ref().unwrap().buffer.capacity(),
                initial_capacity
            );
            let result = database.query("SELECT 42::bigint", &[]).await.unwrap();
            assert_eq!(i64::try_from(field(result.rows())).unwrap(), 42);
            server.await.unwrap();
        });
    }

    #[test]
    fn cancelling_batch_execution_discards_the_connection() {
        runtime().block_on(async {
            let (client, mut server) = duplex(64);
            let mut database = connection(client, BufferPool::new(1, 64));
            {
                let mut batch = std::pin::pin!(database.batch_execute("SELECT pg_sleep(1)"));
                poll_fn(|cx| {
                    assert!(batch.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                assert_eq!(
                    read_request(&mut server, b'Q', &mut [0; 64]).await,
                    b"SELECT pg_sleep(1)\0"
                );
            }
            assert!(database.is_closed());
            assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
        });
    }

    #[test]
    fn batch_reader_waits_for_demand_and_discards_on_drop_or_cancellation() {
        const FIRST: &[u8] = b"D\0\0\0\x12\0\x01\0\0\0\x08\0\0\0\0\0\0\0\x07";
        const SUSPENDED: &[u8] = b"s\0\0\0\x04";
        const EXECUTE_ONE: &[u8] = b"\0\0\0\0\x01";

        runtime().block_on(async {
            for start_next in [false, true] {
                let (client, mut server) = duplex(2048);
                let mut database = connection(client, BufferPool::new(1, 256));
                let server = tokio::spawn(async move {
                    expect_request(&mut server, b"PB").await;
                    assert_eq!(
                        read_request(&mut server, b'E', &mut [0; 64]).await,
                        EXECUTE_ONE
                    );
                    expect_request(&mut server, b"H").await;
                    server
                        .write_all(&[PARSED, BOUND, FIRST, SUSPENDED].concat())
                        .await
                        .unwrap();
                    server
                });

                let mut batches = database
                    .query_batches("SELECT 7::bigint", &[], NonZeroU32::MIN)
                    .await
                    .unwrap();
                let batch = batches.next_batch().await.unwrap().unwrap();
                assert_eq!(i64::try_from(field(batch.rows())).unwrap(), 7);
                let mut server = server.await.unwrap();
                {
                    let mut read = std::pin::pin!(server.read_u8());
                    poll_fn(|cx| {
                        assert!(read.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                }
                if start_next {
                    {
                        let mut next = std::pin::pin!(batches.next_batch());
                        poll_fn(|cx| {
                            assert!(next.as_mut().poll(cx).is_pending());
                            Poll::Ready(())
                        })
                        .await;
                        assert_eq!(
                            read_request(&mut server, b'E', &mut [0; 64]).await,
                            EXECUTE_ONE
                        );
                        expect_request(&mut server, b"H").await;
                    }
                    assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
                    assert!(batches.next_batch().await.is_err());
                }
                drop(batches);
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
                assert!(database.is_closed());
                assert!(database.receive.lease.is_none());
            }
        });
    }

    #[test]
    fn cached_queries_reuse_only_matching_parse_oids_and_recover_without_replay() {
        const SQL: &str = "SELECT $1::bigint";
        const FIRST: &[u8] = b"rowframe_cache_00\0";
        const SECOND: &[u8] = b"rowframe_cache_01\0";
        const CLOSED: &[u8] = b"3\0\0\0\x04";
        const UNKNOWN: &[u8] = b"E\0\0\0\x0cC26000\0\0";
        const DISCARDED: &[u8] = b"C\0\0\0\x10DISCARD ALL\0Z\0\0\0\x05I";

        async fn expect_parse(server: &mut DuplexStream, name: &[u8], oid: u32) {
            let mut buffer = [0; 64];
            assert_eq!(
                read_request(server, b'P', &mut buffer).await,
                [name, SQL.as_bytes(), b"\0\0\x01", &oid.to_be_bytes()].concat()
            );
        }

        async fn expect_bind(server: &mut DuplexStream, name: &[u8]) {
            let mut buffer = [0; 64];
            let body = read_request(server, b'B', &mut buffer).await;
            assert_eq!(body[0], 0); // unnamed portal
            assert!(body[1..].starts_with(name));
            expect_request(server, b"ES").await;
        }

        runtime().block_on(async {
            let (client, mut server) = duplex(2048);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                let parsed_and_bound = [PARSED, BOUND].concat();

                expect_parse(&mut server, FIRST, 20).await;
                expect_bind(&mut server, FIRST).await;
                send_row(&mut server, 10, &parsed_and_bound, &[]).await;

                expect_parse(&mut server, SECOND, 23).await;
                expect_bind(&mut server, SECOND).await;
                send_row(&mut server, 11, &parsed_and_bound, &[]).await;

                expect_parse(&mut server, b"rowframe\0", 20).await;
                expect_request(&mut server, b"S").await;
                server.write_all(&[PARSED, READY].concat()).await.unwrap();

                expect_bind(&mut server, FIRST).await;
                send_row(&mut server, 12, BOUND, &[]).await;

                expect_bind(&mut server, FIRST).await;
                server.write_all(&[UNKNOWN, READY].concat()).await.unwrap();

                let mut buffer = [0; 64];
                assert_eq!(
                    read_request(&mut server, b'C', &mut buffer).await,
                    [b"S".as_slice(), FIRST].concat(),
                );
                expect_parse(&mut server, FIRST, 20).await;
                expect_bind(&mut server, FIRST).await;
                send_row(&mut server, 13, &[CLOSED, &parsed_and_bound].concat(), &[]).await;

                control_reply(&mut server, "DISCARD ALL", DISCARDED).await;

                expect_parse(&mut server, FIRST, 20).await;
                expect_bind(&mut server, FIRST).await;
                send_row(&mut server, 14, &parsed_and_bound, &[]).await;
            });

            let result = database.query_cached(SQL, &[&10_i64]).await.unwrap();
            assert_eq!(i64::try_from(field(result.rows())).unwrap(), 10);
            let result = database.query_cached(SQL, &[&11_i32]).await.unwrap();
            assert_eq!(i64::try_from(field(result.rows())).unwrap(), 11);

            let _ = database
                .prepare_typed(SQL, &[ParamType::BigInt])
                .await
                .unwrap();
            let result = database.execute_cached(SQL, &[&12_i64]).await.unwrap();
            assert_eq!(result.rows_affected(), 1);

            assert!(matches!(
                database.execute_cached(SQL, &[&13_i64]).await,
                Err(Error::Postgres(error)) if error.sqlstate() == Some("26000")
            ));
            let result = database.query_cached(SQL, &[&13_i64]).await.unwrap();
            assert_eq!(i64::try_from(field(result.rows())).unwrap(), 13);

            let _ = database.query("DISCARD ALL", &[]).await.unwrap();
            assert!(!database.database.has_prepared);
            let result = database.query_cached(SQL, &[&14_i64]).await.unwrap();
            assert_eq!(i64::try_from(field(result.rows())).unwrap(), 14);
            server.await.unwrap();
        });
    }

    #[test]
    fn empty_lookups_keep_the_receive_buffer_and_unread_bytes() {
        const SQL: &str = "SELECT 42::bigint WHERE $1";
        const EMPTY: &[u8] = b"C\0\0\0\rSELECT 0\0";
        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(0, 256));
            let storage = database.receive.lease.as_ref().unwrap().buffer.as_ptr();
            let server = tokio::spawn(async move {
                expect_request(&mut server, b"PBES").await;
                let miss = [PARSED, BOUND, NOTICE, EMPTY, READY, &NOTICE[..2]].concat();
                server.write_all(&miss).await.unwrap();
                expect_request(&mut server, b"BES").await;
                send_row(
                    &mut server,
                    42,
                    &[&NOTICE[2..], BOUND, NOTICE].concat(),
                    &[],
                )
                .await;
            });

            let miss = database
                .query_optional::<WireNumber>(SQL, &[&false])
                .await
                .unwrap();
            assert!(miss.is_none());
            assert_eq!(
                database.receive.lease.as_ref().unwrap().buffer.as_ptr(),
                storage
            );
            assert_eq!(database.receive.read_ahead.capacity(), 0);
            let hit = database
                .query_one::<WireNumber>(SQL, &[&true])
                .await
                .unwrap();
            assert!(database.receive.lease.is_none());
            assert_eq!(i64::from_be_bytes(*hit.project().unwrap()), 42);
            server.await.unwrap();
        });
    }

    #[test]
    fn queries_reuse_buffers_and_detached_results_keep_their_storage() {
        runtime().block_on(async {
            let (client, mut server) = duplex(2048);
            let mut database = connection(client, BufferPool::new(2, 256));
            let server = tokio::spawn(async move {
                let direct = [PARSED, BOUND].concat();
                expect_request(&mut server, b"PBES").await;
                send_row(&mut server, 10, &direct, &[]).await;
                expect_request(&mut server, b"PBES").await;
                send_row(&mut server, 11, &direct, &NOTICE[..2]).await;
                expect_request(&mut server, b"PBES").await;
                let with_notice = [&NOTICE[2..], direct.as_slice()].concat();
                send_row(&mut server, 22, &with_notice, &[]).await;
                expect_request(&mut server, b"PBES").await;
                send_row(&mut server, 33, &direct, &[]).await;
                let mut parse = [0; 32];
                assert_eq!(
                    read_request(&mut server, b'P', &mut parse).await,
                    b"rowframe\0SELECT $1::bigint\0\0\0",
                );
                expect_request(&mut server, b"S").await;
                server.write_all(&[PARSED, READY].concat()).await.unwrap();
                expect_request(&mut server, b"BES").await;
                send_row(&mut server, 44, BOUND, &[]).await;
                expect_request(&mut server, b"BES").await;
                send_row(&mut server, 55, BOUND, &[]).await;
                expect_request(&mut server, b"BES").await;
                send_row(&mut server, 66, BOUND, &[]).await;
            });

            let format = PostgresFormat::Binary;
            let preliminary = database.query_raw("SELECT 10", &[], format).await.unwrap();
            let address = field(preliminary.rows()).as_bytes().unwrap().as_ptr();

            let first = database.query_raw("SELECT 11", &[], format).await.unwrap();
            assert_eq!(first.row_count(), 1);
            assert_eq!(field(first.rows()).as_bytes().unwrap().as_ptr(), address);
            let first = first.take_buffer().unwrap();
            assert_eq!(first.row_count(), 1);
            let first_field = field(first.rows());
            assert_eq!(first_field.as_bytes().unwrap().as_ptr(), address);
            assert!(database.receive.lease.is_none());
            assert_eq!(database.receive.read_ahead, &NOTICE[..2]);

            let mut database = database.map_stream(Box::new);
            let second = database
                .query_raw("SELECT 22", &[], format)
                .await
                .unwrap()
                .take_buffer()
                .unwrap();
            assert_eq!(i64::try_from(first_field).unwrap(), 11);
            assert_eq!(i64::try_from(field(second.rows())).unwrap(), 22);
            assert_ne!(field(second.rows()).as_bytes().unwrap().as_ptr(), address);
            drop(first);

            let third = database
                .query("SELECT 33", &[])
                .await
                .unwrap()
                .into_typed::<WireNumber>();
            let third_field = third.rows().next().unwrap().unwrap();
            assert_eq!(i64::from_be_bytes(*third_field), 33);
            #[cfg(feature = "postgres-buffer-pool")]
            assert_eq!(third_field.as_ptr(), address);
            let mut statement = database.prepare("SELECT $1::bigint").await.unwrap();
            let fourth = statement.query(&[&44_i64]).await.unwrap();
            let fourth = fourth.take_buffer().unwrap();
            let fifth = statement
                .query(&[&55_i64])
                .await
                .unwrap()
                .take_buffer()
                .unwrap();
            assert_eq!(
                statement.execute(&[&66_i64]).await.unwrap().rows_affected(),
                1
            );
            let second = second.into_typed::<WireNumber>();
            drop(database);
            tokio::spawn(async move {
                let second_field = (&second).into_iter().next().unwrap().unwrap();
                assert_eq!(i64::from_be_bytes(*second_field), 22);
                let fourth_field = field(fourth.rows());
                assert_eq!(i64::try_from(fourth_field).unwrap(), 44);
                assert_eq!(i64::try_from(field(fifth.rows())).unwrap(), 55);
            })
            .await
            .unwrap();
            server.await.unwrap();
        });
    }

    #[test]
    fn cancellation_returns_the_lease_and_closes_the_connection() {
        runtime().block_on(async {
            let (client, _server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            #[cfg(feature = "postgres-buffer-pool")]
            let storage = database.receive.lease.as_ref().unwrap().buffer.as_ptr();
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
            assert!(database.receive.lease.is_none());
            #[cfg(feature = "postgres-buffer-pool")]
            assert_eq!(
                database.receive.cache.acquire().unwrap().buffer.as_ptr(),
                storage
            );
        });
    }

    #[test]
    fn commit_tagged_as_rollback_reports_rollback_and_keeps_the_session() {
        use crate::postgres::PostgresError;

        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                control_reply(&mut server, "BEGIN", BEGUN).await;
                control_reply(&mut server, "COMMIT", ROLLED_BACK).await;
                control_reply(&mut server, "BEGIN", BEGUN).await;
                control_reply(&mut server, "ROLLBACK", ROLLED_BACK).await;
            });

            let error = database.begin().await.unwrap().commit().await.unwrap_err();
            assert!(matches!(
                error,
                Error::Postgres(PostgresError::TransactionRolledBack)
            ));
            assert_eq!(
                database.transaction_status(),
                Some(PostgresTransactionStatus::Idle)
            );
            database.begin().await.unwrap().rollback().await.unwrap();
            assert!(!database.is_closed());
            server.await.unwrap();
        });
    }

    #[test]
    fn scoped_transaction_returns_the_value_and_rolls_back_operation_errors() {
        use crate::postgres::TransactionFinishError;

        fn require_send(_: &impl Send) {}

        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                control_reply(&mut server, "BEGIN", BEGUN).await;
                control_reply(
                    &mut server,
                    "UPDATE example SET value = 1",
                    b"C\0\0\0\rUPDATE 1\0Z\0\0\0\x05T",
                )
                .await;
                control_reply(&mut server, "COMMIT", b"C\0\0\0\x0bCOMMIT\0Z\0\0\0\x05I").await;
                control_reply(&mut server, "BEGIN", BEGUN).await;
                control_reply(&mut server, "ROLLBACK", ROLLED_BACK).await;
                control_reply(&mut server, "BEGIN", BEGUN).await;
                expect_control(&mut server, "ROLLBACK").await;
            });

            let scope = database.begin().await.unwrap().run(async |tx| {
                tx.execute("UPDATE example SET value = 1", &[])
                    .await
                    .map(|result| result.rows_affected())
            });
            require_send(&scope);
            let changed = scope.await.unwrap();
            assert_eq!(changed, 1);

            let error = database
                .begin()
                .await
                .unwrap()
                .finish(Err::<(), _>("rejected"))
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                TransactionFinishError::Operation {
                    error: "rejected",
                    rollback: None
                }
            ));
            assert_eq!(
                database.transaction_status(),
                Some(PostgresTransactionStatus::Idle)
            );

            let error = database
                .begin()
                .await
                .unwrap()
                .finish(Err::<(), _>("rejected again"))
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                TransactionFinishError::Operation {
                    error: "rejected again",
                    rollback: Some(Error::Io(_))
                }
            ));
            assert!(database.is_closed());
            server.await.unwrap();
        });
    }

    #[test]
    fn finish_distinguishes_commit_rejection_from_unknown_outcome() {
        use crate::postgres::{PostgresError, TransactionFinishError};

        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                control_reply(&mut server, "BEGIN", BEGUN).await;
                control_reply(
                    &mut server,
                    "COMMIT",
                    b"E\0\0\0\x0cC23503\0\0Z\0\0\0\x05I",
                )
                .await;
                control_reply(&mut server, "BEGIN", BEGUN).await;
                expect_control(&mut server, "COMMIT").await;
            });

            let error = database.begin().await.unwrap().finish(Ok::<_, ()>(2)).await.unwrap_err();
            assert!(matches!(error, TransactionFinishError::Commit(Error::Postgres(error)) if error.sqlstate() == Some("23503")));
            assert_eq!(database.transaction_status(), Some(PostgresTransactionStatus::Idle));

            let error = database.begin().await.unwrap().finish(Ok::<_, ()>(3)).await.unwrap_err();
            assert!(matches!(error, TransactionFinishError::CommitOutcomeUnknown(Error::Postgres(PostgresError::CommitOutcomeUnknown(cause))) if matches!(*cause, Error::Io(_))));
            assert!(database.is_closed());
            server.await.unwrap();
        });
    }

    #[test]
    fn cancelling_scoped_transaction_closes_the_socket() {
        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                control_reply(&mut server, "BEGIN", BEGUN).await;
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            });

            {
                let transaction = database.begin().await.unwrap();
                let mut scope = std::pin::pin!(
                    transaction
                        .run(async |_| { std::future::pending::<Result<(), Error>>().await })
                );
                poll_fn(|context| {
                    assert!(scope.as_mut().poll(context).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            assert!(database.is_closed());
            server.await.unwrap();
        });
    }

    #[test]
    fn committing_a_failed_transaction_sends_rollback() {
        use crate::postgres::PostgresError;

        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                control_reply(&mut server, "BEGIN", BEGUN).await;
                control_reply(
                    &mut server,
                    "SELECT 1 / 0",
                    b"E\0\0\0\x0cC22012\0\0Z\0\0\0\x05E",
                )
                .await;
                control_reply(&mut server, "ROLLBACK", ROLLED_BACK).await;
            });

            let mut transaction = database.begin().await.unwrap();
            assert!(matches!(
                transaction.query("SELECT 1 / 0", &[]).await,
                Err(Error::Postgres(PostgresError::Server { .. }))
            ));
            let error = transaction.commit().await.unwrap_err();
            assert!(matches!(
                error,
                Error::Postgres(PostgresError::TransactionRolledBack)
            ));
            assert_eq!(
                database.transaction_status(),
                Some(PostgresTransactionStatus::Idle)
            );
            server.await.unwrap();
        });
    }

    #[test]
    fn connection_loss_after_sending_commit_has_an_unknown_outcome() {
        use crate::postgres::PostgresError;

        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                control_reply(&mut server, "BEGIN", BEGUN).await;
                expect_control(&mut server, "COMMIT").await;
            });

            let error = database.begin().await.unwrap().commit().await.unwrap_err();
            let Error::Postgres(PostgresError::CommitOutcomeUnknown(cause)) = error else {
                panic!("expected unknown commit outcome, got {error:?}");
            };
            assert!(matches!(*cause, Error::Io(_)));
            assert_eq!(database.transaction_status(), None);
            assert!(database.is_closed());
            server.await.unwrap();
        });
    }

    #[test]
    fn cancelling_commit_closes_the_socket() {
        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                control_reply(&mut server, "BEGIN", BEGUN).await;
                expect_control(&mut server, "COMMIT").await;
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            });

            {
                let transaction = database.begin().await.unwrap();
                let mut commit = std::pin::pin!(transaction.commit());
                poll_fn(|context| {
                    assert!(commit.as_mut().poll(context).is_pending());
                    Poll::Ready(())
                })
                .await;
            }
            assert!(database.is_closed());
            server.await.unwrap();
        });
    }

    #[test]
    fn dropping_a_transaction_closes_the_socket_and_releases_the_lease() {
        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = connection(client, BufferPool::new(1, 256));
            let server = tokio::spawn(async move {
                control_reply(&mut server, "BEGIN", BEGUN).await;
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            });

            drop(database.begin().await.unwrap());
            assert_eq!(database.transaction_status(), None);
            assert!(database.is_closed());
            assert!(database.receive.lease.is_none());
            server.await.unwrap();
        });
    }

    #[cfg(feature = "postgres-deadpool")]
    #[test]
    fn deadpool_fast_checkout_needs_no_server_response() {
        use std::future::ready;
        use std::sync::Mutex;
        use std::time::Duration;

        use ::deadpool::managed::{Object, Pool};

        use crate::postgres::deadpool::PostgresManager;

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

    #[cfg(feature = "postgres-deadpool")]
    #[test]
    fn deadpool_verify_preserves_prepared_state_and_replaces_a_disconnected_peer() {
        use std::collections::VecDeque;
        use std::future::ready;
        use std::sync::Mutex;
        use std::time::Duration;

        use ::deadpool::managed::{Object, Pool};

        use crate::postgres::deadpool::{PostgresManager, Recycling};

        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let (client, mut server) = duplex(1024);
                let (replacement, _replacement_peer) = duplex(1024);
                let buffers = BufferPool::new(1, 256);
                let mut first = connection(client, buffers.clone());
                first.database.has_prepared = true;
                let connections =
                    Mutex::new(VecDeque::from([first, connection(replacement, buffers)]));
                let manager = PostgresManager::new(move || {
                    ready(
                        connections
                            .lock()
                            .unwrap()
                            .pop_front()
                            .ok_or(Error::Protocol("test factory has no more connections")),
                    )
                })
                .with_recycling(Recycling::Verify);
                let pool = Pool::builder(manager).max_size(1).build().unwrap();
                let id = Object::id(&pool.get().await.unwrap());

                let peer = tokio::spawn(async move {
                    assert_eq!(read_request(&mut server, b'S', &mut []).await, b"");
                    server.write_all(READY).await.unwrap();
                });
                {
                    let reused = tokio::time::timeout(Duration::from_secs(1), pool.get())
                        .await
                        .expect("verification did not complete")
                        .unwrap();
                    assert_eq!(Object::id(&reused), id);
                    assert!(reused.database.has_prepared);
                }
                peer.await.unwrap();

                let replacement = pool.get().await.unwrap();
                assert_ne!(Object::id(&replacement), id);
            });
    }

    #[cfg(feature = "postgres-deadpool")]
    #[test]
    fn deadpool_expires_old_connections_at_checkout() {
        use std::future::ready;
        use std::time::{Duration, Instant};

        use ::deadpool::managed::{Manager, Metrics};

        use crate::postgres::deadpool::PostgresManager;

        runtime().block_on(async {
            let (client, _server) = duplex(1024);
            let mut connection = connection(client, BufferPool::new(1, 256));
            let long = Duration::from_secs(30);
            let short = Duration::from_secs(5);
            let now = Instant::now();
            let manager = PostgresManager::new(|| {
                ready(Err::<PooledPostgresConnection<DuplexStream>, _>(
                    Error::Protocol("test uses an existing connection"),
                ))
            })
            .with_max_lifetime(long)
            .with_idle_timeout(short);
            let mut metrics = Metrics {
                created: now - long,
                recycled: Some(now),
                ..Metrics::default()
            };
            assert!(manager.recycle(&mut connection, &metrics).await.is_err());

            metrics.created = now - short;
            metrics.recycled = None;
            assert!(manager.recycle(&mut connection, &metrics).await.is_err());

            metrics.recycled = Some(now);
            assert!(manager.recycle(&mut connection, &metrics).await.is_ok());
        });
    }
}
