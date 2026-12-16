use std::io;
use std::num::NonZeroU32;
use std::ops::Range;
#[cfg(unix)]
use std::path::Path;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpStream, ToSocketAddrs};
#[cfg(feature = "postgres-async-tls")]
use tokio_rustls::{TlsConnector, client::TlsStream};

use super::auth::{Startup, StartupAction};
use super::batches::{BatchBuffer, PostgresRowBatches};
use super::encode::{self, Part};
use super::param::Parameters;
use super::receive::{
    CompletedExchange, Exchange, ExchangeOutput, Frame, Phase, PostgresTransactionStatus,
    PreparedChange, Reader, ResultMode, SessionEffects,
};
use super::statement_cache::{CachedRequest, StatementCache};
#[cfg(feature = "postgres-async-tls")]
use super::tls::{self, PostgresTlsConfig};
use super::transaction::private::Session;
use super::transaction_control::BEGIN_COMMAND_LEN;
use super::type_cache::TypeCache;
use super::{
    ExecuteResult, ParamType, PostgresCredentials, PostgresFormat, PostgresFormats,
    PostgresStartupOptions, ToSql,
};
use super::{Transaction, TransactionConnection, TransactionOptions};
use super::{prepare_message, query_message};
use crate::{Error, FromSql, Response, projection};

const WRITE_CHUNK: usize = 8192;

/// A Tokio PostgreSQL connection with a caller-owned receive buffer.
///
/// Responses borrow the connection until their last use. Dropping a query or
/// prepare future while the exchange is in progress closes the connection.
///
/// # Choosing a query method
///
/// - [`query`](Self::query) accepts dynamic SQL and returns raw rows.
/// - [`query_typed`](Self::query_typed) takes static SQL and defers decoding until iteration.
/// - [`query_one`](Self::query_one) and [`query_optional`](Self::query_optional) check row count.
/// - [`query_value`](Self::query_value) reads the first column of the first row.
///   Use [`query_scalar`](Self::query_scalar) to require exactly one row and column.
/// - [`query_batches`](Self::query_batches) fetches a large result incrementally.
///
/// ```no_run
/// use rowframe::{Error, postgres::{AsyncPostgresConnection, PostgresCredentials}};
///
/// # async fn read() -> Result<(), Error> {
/// let credentials = PostgresCredentials { user: "app", database: "app", password: None };
/// let mut bytes = Vec::with_capacity(16 * 1024);
/// let mut db = AsyncPostgresConnection::connect_tcp(
///     ("127.0.0.1", 5432), credentials, &mut bytes,
/// ).await?;
/// let rows = db.query_typed::<(i64, String)>(
///     "SELECT id, name FROM account WHERE id > $1 ORDER BY id", &[&42_i64],
/// ).await?;
/// for row in rows.rows() {
///     let (id, name) = row?;
///     println!("{id} {name}");
/// }
/// # Ok(())
/// # }
/// ```
///
/// The example uses plain TCP on loopback. Enable `postgres-async-tls` for
/// a verified TLS session. Use [`super::PooledPostgresConnection`] to retain a
/// response while issuing another query on the same connection.
#[must_use]
pub struct AsyncPostgresConnection<'buffer, S> {
    pub(super) database: Database<S>,
    buffer: &'buffer mut Vec<u8>,
    parameter_buffer: Vec<u8>,
}

impl<'buffer> AsyncPostgresConnection<'buffer, TcpStream> {
    /// Connect using PostgreSQL over plain TCP.
    pub async fn connect_tcp(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        Self::connect_tcp_with_options(addr, credentials, PostgresStartupOptions::default(), buffer)
            .await
    }

    pub(super) async fn connect_tcp_with_options(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let message = encode::startup_with_options(credentials, options)?;
        let stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        let startup = Startup::new(credentials, false, None);
        Self::start(stream, buffer, message, startup).await
    }
}

#[cfg(unix)]
impl<'buffer> AsyncPostgresConnection<'buffer, UnixStream> {
    /// Connect to a PostgreSQL Unix-domain socket. `path` names the socket file.
    pub async fn connect_unix(
        path: impl AsRef<Path>,
        credentials: PostgresCredentials<'_>,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        Self::connect_unix_with_options(
            path,
            credentials,
            PostgresStartupOptions::default(),
            buffer,
        )
        .await
    }

    pub(super) async fn connect_unix_with_options(
        path: impl AsRef<Path>,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let message = encode::startup_with_options(credentials, options)?;
        let stream = UnixStream::connect(path).await?;
        let startup = Startup::new(credentials, false, None);
        Self::start(stream, buffer, message, startup).await
    }
}

#[cfg(feature = "postgres-async-tls")]
impl<'buffer> AsyncPostgresConnection<'buffer, TlsStream<TcpStream>> {
    /// Connect using TLS. The server certificate must match `server_name` and
    /// chain to a root in `tls_config`.
    pub async fn connect_tls(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        tls_config: &PostgresTlsConfig,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        Self::connect_tls_with_options(
            addr,
            server_name,
            credentials,
            PostgresStartupOptions::default(),
            tls_config,
            buffer,
        )
        .await
    }

    pub(super) async fn connect_tls_with_options(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
        tls_config: &PostgresTlsConfig,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let message = encode::startup_with_options(credentials, options)?;
        let name = tls::server_name(server_name)?;
        let mut stream = TcpStream::connect(addr).await?;
        stream.set_nodelay(true)?;
        stream.write_all(&tls::SSL_REQUEST).await?;
        stream.flush().await?;
        tls::check_ssl_response(stream.read_u8().await?)?;

        let stream = TlsConnector::from(tls_config.rustls())
            .connect(name, stream)
            .await?;
        let (_, session) = stream.get_ref();
        let certificate = session.peer_certificates().and_then(|chain| chain.first());
        let startup = Startup::new(credentials, true, tls::channel_binding(certificate));
        Self::start(stream, buffer, message, startup).await
    }
}

impl<S> AsyncPostgresConnection<'_, S> {
    /// Return whether the local connection has already been closed.
    pub fn is_closed(&self) -> bool {
        self.database.status().is_none()
    }

    /// Return the last transaction status reported by PostgreSQL.
    /// Returns `None` if the local connection is closed.
    pub fn transaction_status(&self) -> Option<PostgresTransactionStatus> {
        self.database.status()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> AsyncPostgresConnection<'_, S> {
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
    for AsyncPostgresConnection<'_, S>
{
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Session for AsyncPostgresConnection<'_, S> {
    fn status(&self) -> Option<PostgresTransactionStatus> {
        self.transaction_status()
    }

    fn discard(&mut self) {
        self.database.discard();
    }

    async fn execute_control(&mut self, sql: &str) -> Result<ExecuteResult, Error> {
        self.execute(sql, &[]).await
    }
}

impl<'buffer, S: AsyncRead + AsyncWrite + Unpin> AsyncPostgresConnection<'buffer, S> {
    async fn start<'message>(
        mut stream: S,
        buffer: &'buffer mut Vec<u8>,
        message: impl Iterator<Item = Part<'message>>,
        mut startup: Startup<'_>,
    ) -> Result<Self, Error> {
        let mut write_buffer = Vec::new();
        write_message(&mut stream, &mut write_buffer, message).await?;
        let mut reader = Reader::new(buffer, 0..0);
        let transaction_status = loop {
            let frame = read_frame(&mut stream, &mut reader).await?;
            match startup.accept_async(frame).await? {
                StartupAction::Continue => {}
                StartupAction::Ready(status) => break status,
                StartupAction::Password {
                    bytes,
                    nul_terminate,
                } => {
                    write_message(
                        &mut stream,
                        &mut write_buffer,
                        encode::password(bytes, nul_terminate)?,
                    )
                    .await?;
                }
                StartupAction::SaslInitial { mechanism, data } => {
                    write_message(
                        &mut stream,
                        &mut write_buffer,
                        encode::sasl_initial(mechanism, data)?,
                    )
                    .await?;
                }
            }
        };
        let database = Database::new(stream, reader.unread(), transaction_status);
        Ok(Self {
            database,
            buffer,
            parameter_buffer: Vec::new(),
        })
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
        requests.run(&mut self.database, self.buffer).await
    }

    /// Execute one SQL statement with all result fields in binary format.
    pub async fn query<'query>(
        &'query mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Response<'query>, Error> {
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
            BatchBuffer::Direct(self.buffer),
            &mut self.parameter_buffer,
            sql,
            params,
            batch_size,
            formats,
        )
        .await
    }

    /// Execute one SQL statement and read the field count from each wire row.
    pub async fn query_raw<'query>(
        &'query mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        formats: impl Into<PostgresFormats<'query>>,
    ) -> Result<Response<'query>, Error> {
        let formats = formats.into();
        let output = self
            .run(
                sql,
                params,
                formats,
                ResultMode::Rows(formats.expected_count()),
            )
            .await?;
        Ok(Response::new(&self.buffer[output.rows], formats))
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
        self.database
            .exchange(
                self.buffer,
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
    ) -> Result<Response<'_>, Error> {
        let output = self
            .run_cached(
                sql,
                params,
                PostgresFormat::Binary.into(),
                ResultMode::Rows(None),
            )
            .await?;
        Ok(Response::new(
            &self.buffer[output.rows],
            PostgresFormat::Binary.into(),
        ))
    }

    /// Execute cached SQL with a wire format for each result column.
    /// Some extension types, including PostGIS bounding boxes, need text format.
    pub async fn query_cached_with_formats<'conn>(
        &'conn mut self,
        sql: &'static str,
        params: &[&(dyn ToSql + Sync)],
        formats: PostgresFormats<'conn>,
    ) -> Result<Response<'conn>, Error> {
        let output = self
            .run_cached(
                sql,
                params,
                formats,
                ResultMode::Rows(formats.expected_count()),
            )
            .await?;
        Ok(Response::new(&self.buffer[output.rows], formats))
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

    super::typed_query::typed_queries!(Response<'_>);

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
        let output = database
            .exchange(self.buffer, phase, mode, &mut message)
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
        self.database
            .exchange(self.buffer, Phase::ParseQuery, mode, &mut message)
            .await
    }

    /// Prepare with server-inferred parameter types and binary results.
    ///
    /// Binary bind values must match the types inferred by PostgreSQL.
    pub async fn prepare(
        &mut self,
        sql: &str,
    ) -> Result<AsyncPostgresStatement<'_, 'static, S>, Error> {
        self.prepare_raw(sql, PostgresFormat::Binary).await
    }

    /// Prepare with declared parameter types and binary results.
    pub async fn prepare_typed<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
    ) -> Result<AsyncPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_typed_raw(sql, parameter_types, PostgresFormat::Binary)
            .await
    }

    /// Prepare with server-inferred parameter types and custom result formats.
    ///
    /// Binary bind values must match the types inferred by PostgreSQL.
    pub async fn prepare_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<AsyncPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_with(sql, None, formats.into()).await
    }

    /// Prepare with declared parameter types and custom result formats.
    ///
    /// Supply one type per parameter, using [`ParamType::Infer`] for server inference.
    pub async fn prepare_typed_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<AsyncPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_with(sql, Some(parameter_types), formats.into())
            .await
    }

    async fn prepare_with<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: Option<&'schema [ParamType]>,
        formats: PostgresFormats<'schema>,
    ) -> Result<AsyncPostgresStatement<'conn, 'schema, S>, Error> {
        let (phase, mut message) = prepare_message(
            sql,
            parameter_types.unwrap_or_default(),
            self.database.has_prepared,
        )?;
        self.database
            .exchange(self.buffer, phase, ResultMode::Rows(None), &mut message)
            .await?;
        self.database.has_prepared = true;
        Ok(AsyncPostgresStatement {
            database: &mut self.database,
            buffer: self.buffer,
            parameter_buffer: &mut self.parameter_buffer,
            parameter_types,
            formats,
        })
    }
}

/// A prepared PostgreSQL statement that borrows its Tokio connection.
#[must_use]
pub struct AsyncPostgresStatement<'conn, 'schema, S> {
    database: &'conn mut Database<S>,
    buffer: &'conn mut Vec<u8>,
    parameter_buffer: &'conn mut Vec<u8>,
    parameter_types: Option<&'schema [ParamType]>,
    formats: PostgresFormats<'schema>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncPostgresStatement<'_, '_, S> {
    /// Pipeline parameter sets for this prepared statement in iterator order.
    ///
    /// Pass an empty reusable queue. All sets are encoded before any are sent.
    /// A local binding error leaves the statement usable. Server errors appear
    /// in the returned iterator, and cancellation during I/O closes the session.
    /// Results use the statement's configured field formats.
    ///
    /// ```no_run
    /// use rowframe::{Error, postgres::{AsyncPostgresConnection, PostgresPipeline}};
    /// # async fn run(db: &mut AsyncPostgresConnection<'_, tokio::net::TcpStream>) -> Result<(), Error> {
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
        queue
            .submit(self.database, self.buffer, count, Phase::Bind, self.formats)
            .await
    }

    /// Execute the statement with a fresh value for each parameter.
    pub async fn query(&mut self, params: &[&(dyn ToSql + Sync)]) -> Result<Response<'_>, Error> {
        let output = self
            .run(
                params,
                self.formats,
                ResultMode::Rows(self.formats.expected_count()),
            )
            .await?;
        Ok(Response::new(&self.buffer[output.rows], self.formats))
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
        let params = Parameters::new(params, self.parameter_types, self.parameter_buffer)?;
        let mut message = encode::execute(params.as_slice(), self.parameter_buffer, formats)?;
        self.database
            .exchange(self.buffer, Phase::Bind, mode, &mut message)
            .await
    }
}

pub(super) struct Database<S> {
    pub(super) stream: Option<S>,
    pub(super) unread: Range<usize>,
    pub(super) has_prepared: bool,
    pub(super) transaction_status: PostgresTransactionStatus,
    pub(super) statement_cache: StatementCache,
    pub(super) type_cache: TypeCache,
    pub(super) portal_pending: bool,
    // Reused after authentication. Large parts are sent directly.
    pub(super) write_buffer: Vec<u8>,
}

impl<S> Database<S> {
    pub(super) fn new(
        stream: S,
        unread: Range<usize>,
        transaction_status: PostgresTransactionStatus,
    ) -> Self {
        Self {
            stream: Some(stream),
            unread,
            has_prepared: false,
            transaction_status,
            statement_cache: StatementCache::default(),
            type_cache: TypeCache::default(),
            portal_pending: false,
            write_buffer: Vec::new(),
        }
    }

    pub(super) fn map_stream<T>(self, map: impl FnOnce(S) -> T) -> Database<T> {
        let Self {
            stream,
            unread,
            has_prepared,
            transaction_status,
            statement_cache,
            type_cache,
            portal_pending,
            write_buffer,
        } = self;
        Database {
            stream: stream.map(map),
            unread,
            has_prepared,
            transaction_status,
            statement_cache,
            type_cache,
            portal_pending,
            write_buffer,
        }
    }

    pub(super) fn status(&self) -> Option<PostgresTransactionStatus> {
        (!self.portal_pending && self.stream.is_some()).then_some(self.transaction_status)
    }

    pub(super) fn discard(&mut self) {
        self.stream = None;
        self.unread = 0..0;
        self.has_prepared = false;
        self.portal_pending = false;
        self.statement_cache = StatementCache::default();
        self.type_cache.clear();
    }

    pub(super) fn discard_pending_portal(&mut self) {
        if self.portal_pending {
            self.discard();
        }
    }

    pub(super) fn finish_exchange(
        &mut self,
        response: CompletedExchange,
        session_effects: SessionEffects,
        unread: Range<usize>,
    ) -> Result<ExchangeOutput, Error> {
        self.unread = unread;
        self.portal_pending = false;
        self.transaction_status = response.status;
        match session_effects.prepared {
            PreparedChange::DiscardAll => {
                self.has_prepared = false;
                self.statement_cache.reset();
            }
            PreparedChange::Invalidate => self.statement_cache.invalidate(),
            PreparedChange::None if response.result.is_err() => {
                self.statement_cache.invalidate();
            }
            PreparedChange::None => {}
        }
        if session_effects.types || response.result.is_err() {
            self.type_cache.clear();
        }
        response.result
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Database<S> {
    // Borrow large message iterators at the call site to keep a single copy
    // in the query future as it awaits the nested transport calls.
    pub(super) async fn exchange<'message>(
        &mut self,
        buffer: &mut Vec<u8>,
        phase: Phase,
        mode: ResultMode,
        message: impl Iterator<Item = Part<'message>>,
    ) -> Result<ExchangeOutput, Error> {
        self.exchange_with_notifications(buffer, phase, mode, message, |_| Ok(()))
            .await
    }

    pub(super) async fn exchange_with_notifications<'message>(
        &mut self,
        buffer: &mut Vec<u8>,
        phase: Phase,
        mode: ResultMode,
        message: impl Iterator<Item = Part<'message>>,
        mut on_notification: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<ExchangeOutput, Error> {
        // A forgotten batch reader cannot leave its session available to a new query.
        if self.portal_pending && !matches!(phase, Phase::ClosePortal) {
            self.discard();
        }
        let mut transport = ExchangeTransport {
            database: self,
            keep_connection: false,
        };
        let database = &mut *transport.database;
        let stream = database
            .stream
            .as_mut()
            .ok_or(Error::Protocol("PostgreSQL connection is closed"))?;
        write_message(stream, &mut database.write_buffer, message).await?;

        let mut reader = Reader::new(buffer, std::mem::take(&mut database.unread));
        let mut exchange = Exchange::new(phase, mode);
        loop {
            // Process all complete frames already in the receive buffer.
            let Some(end) = reader.frame_end()? else {
                if matches!(mode, ResultMode::Discard) {
                    reader.reclaim_consumed();
                }
                read_more(stream, &mut reader)
                    .await
                    .map_err(|error| exchange.read_error(error))?;
                continue;
            };
            let frame = reader.take_frame(end);
            if let Some(response) =
                exchange.accept_with_notifications(frame, &mut on_notification)?
            {
                transport.keep_connection = true;
                return transport.database.finish_exchange(
                    response,
                    exchange.session_effects(),
                    reader.unread(),
                );
            }
        }
    }
}

pub(super) struct ExchangeTransport<'stream, S> {
    pub(super) database: &'stream mut Database<S>,
    pub(super) keep_connection: bool,
}

impl<S> Drop for ExchangeTransport<'_, S> {
    fn drop(&mut self) {
        if !self.keep_connection {
            // Errors and cancellation can leave the wire protocol out of sync.
            self.database.discard();
        }
    }
}

pub(super) async fn read_frame<'reader>(
    stream: &mut (impl AsyncRead + Unpin),
    reader: &'reader mut Reader<'_>,
) -> Result<Frame<'reader>, Error> {
    loop {
        if let Some(end) = reader.frame_end()? {
            return Ok(reader.take_frame(end));
        }
        read_more(stream, reader).await?;
    }
}

async fn read_more(
    stream: &mut (impl AsyncRead + Unpin),
    reader: &mut Reader<'_>,
) -> Result<(), Error> {
    loop {
        match stream.read(reader.writable()?).await {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "PostgreSQL closed the connection",
                )
                .into());
            }
            Ok(read) => {
                reader.advance(read);
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) async fn write_message<'message>(
    stream: &mut (impl AsyncWrite + Unpin),
    staging: &mut Vec<u8>,
    parts: impl Iterator<Item = Part<'message>>,
) -> Result<(), Error> {
    staging.clear();
    for part in parts {
        let bytes = part.bytes();
        if bytes.len() > WRITE_CHUNK - staging.len() {
            stream.write_all(staging).await?;
            staging.clear();
        }
        if bytes.len() >= WRITE_CHUNK {
            stream.write_all(bytes).await?;
        } else {
            let required = staging.len() + bytes.len();
            if required > staging.capacity() {
                // Retain enough for small requests and keep the original chunk boundaries.
                let capacity = required.max(staging.capacity() * 2).min(WRITE_CHUNK);
                staging.try_reserve_exact(capacity - staging.len())?;
            }
            staging.extend_from_slice(bytes);
        }
    }
    stream.write_all(staging).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        mem::size_of_val,
        pin::Pin,
        task::{Context, Poll},
    };

    use super::super::{BufferPool, PooledPostgresConnection};
    use super::*;

    #[derive(Default)]
    struct Writes {
        chunks: Vec<Vec<u8>>,
        flushes: usize,
    }

    impl AsyncWrite for Writes {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.chunks.push(bytes.to_vec());
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.flushes += 1;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn query_futures_keep_wire_message_storage_small() {
        fn check(operation: &str, future: impl Future + Send, limit: usize) {
            // Leave room for compiler layout changes while catching another
            // copy of the large PostgreSQL message iterator in the future.
            let size = size_of_val(&future);
            assert!(size <= limit, "{operation} future uses {size} bytes");
        }

        const SQL: &str = "SELECT $1::integer";
        const CACHED_LIMIT: usize = 3072;
        const QUERY_LIMIT: usize = 2560;
        const PREPARE_LIMIT: usize = 2048;

        let value = 1_i32;
        let params: &[&(dyn ToSql + Sync)] = &[&value];

        let (stream, _) = tokio::io::duplex(64);
        let mut buffer = Vec::new();
        let mut direct = AsyncPostgresConnection {
            database: Database::new(stream, 0..0, PostgresTransactionStatus::Idle),
            buffer: &mut buffer,
            parameter_buffer: Vec::new(),
        };
        check(
            "direct cached query",
            direct.query_cached(SQL, params),
            CACHED_LIMIT,
        );
        check("direct query", direct.query(SQL, params), QUERY_LIMIT);
        check("direct prepare", direct.prepare(SQL), PREPARE_LIMIT);

        let (stream, _) = tokio::io::duplex(64);
        let cache = BufferPool::new(1, 64).for_connection();
        let lease = cache.allocate().unwrap();
        let mut pooled = PooledPostgresConnection::from_connected(
            Database::new(stream, 0..0, PostgresTransactionStatus::Idle),
            cache,
            lease,
        );
        check(
            "pooled cached query",
            pooled.query_cached(SQL, params),
            CACHED_LIMIT,
        );
        check("pooled query", pooled.query(SQL, params), QUERY_LIMIT);
        check("pooled prepare", pooled.prepare(SQL), PREPARE_LIMIT);
    }

    #[test]
    fn write_staging_reuses_capacity_and_preserves_chunk_boundaries() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let mut staging = Vec::new();
                let mut stream = Writes::default();
                let large = [7; WRITE_CHUNK + 5];
                let parts: [&[u8]; 4] = [b"prefix", &large, b"tail", b"1"];

                write_message(
                    &mut stream,
                    &mut staging,
                    parts.into_iter().map(Part::Borrowed),
                )
                .await
                .unwrap();
                assert_eq!(stream.chunks, [b"prefix".as_slice(), &large, b"tail1"]);
                assert_eq!(stream.flushes, 1);
                let capacity = staging.capacity();

                let mut stream = Writes::default();
                write_message(
                    &mut stream,
                    &mut staging,
                    [Part::Borrowed(b"fresh")].into_iter(),
                )
                .await
                .unwrap();
                assert_eq!(stream.chunks, [b"fresh".as_slice()]);
                assert_eq!(stream.flushes, 1);
                assert_eq!(staging.capacity(), capacity);
            });
    }
}
