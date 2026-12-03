use std::io;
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
use super::encode::{self, Part};
use super::receive::{Exchange, Frame, Phase, PostgresTransactionStatus, Reader};
#[cfg(feature = "postgres-async-tls")]
use super::tls::{self, PostgresTlsConfig};
use crate::{
    ColumnType, Error, Param, ParamType, PostgresCredentials, PostgresFormats, Response,
    ResultLayout, validate_parameters, validate_sql,
};

const WRITE_CHUNK: usize = 8192;

/// A Tokio PostgreSQL connection with a caller-owned receive buffer.
///
/// Responses borrow the connection until their last use. Dropping a query or
/// prepare future while the exchange is in progress closes the connection.
#[must_use]
pub struct AsyncPostgresConnection<'buffer, S> {
    pub(super) database: Database<S>,
    buffer: &'buffer mut Vec<u8>,
}

impl<'buffer> AsyncPostgresConnection<'buffer, TcpStream> {
    /// Connect using PostgreSQL over plain TCP.
    pub async fn connect_tcp(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let message = encode::startup(credentials)?;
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
        let message = encode::startup(credentials)?;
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
        let message = encode::startup(credentials)?;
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

impl<'buffer, S: AsyncRead + AsyncWrite + Unpin> AsyncPostgresConnection<'buffer, S> {
    async fn start<'message>(
        mut stream: S,
        buffer: &'buffer mut Vec<u8>,
        message: impl Iterator<Item = Part<'message>>,
        mut startup: Startup<'_>,
    ) -> Result<Self, Error> {
        write_message(&mut stream, message).await?;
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
                    write_message(&mut stream, encode::password(bytes, nul_terminate)?).await?;
                }
                StartupAction::SaslInitial { mechanism, data } => {
                    write_message(&mut stream, encode::sasl_initial(mechanism, data)?).await?;
                }
            }
        };
        let database = Database {
            stream: Some(stream),
            unread: reader.unread(),
            has_prepared: false,
            transaction_status,
        };
        Ok(Self { database, buffer })
    }

    /// Execute one SQL statement with columns declared in result order.
    /// An empty column slice is suitable for statements without result columns.
    pub async fn query<'query>(
        &'query mut self,
        sql: &str,
        params: &[Param<'_>],
        columns: &'query [ColumnType],
    ) -> Result<Response<'query>, Error> {
        self.query_layout(sql, params, ResultLayout::Declared(columns))
            .await
    }

    /// Execute one SQL statement and read the field count from each wire row.
    pub async fn query_raw<'query>(
        &'query mut self,
        sql: &str,
        params: &[Param<'_>],
        formats: impl Into<PostgresFormats<'query>>,
    ) -> Result<Response<'query>, Error> {
        self.query_layout(sql, params, ResultLayout::Postgres(formats.into()))
            .await
    }

    async fn query_layout<'query>(
        &'query mut self,
        sql: &str,
        params: &[Param<'_>],
        layout: ResultLayout<'query>,
    ) -> Result<Response<'query>, Error> {
        let message = query_message(sql, params, layout)?;
        let range = self
            .database
            .exchange(
                self.buffer,
                Phase::ParseQuery,
                layout.expected_count(),
                message,
            )
            .await?;
        Ok(Response::new(&self.buffer[range], layout))
    }

    /// Prepare a statement for repeated execution with a declared result layout.
    pub async fn prepare<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        columns: &'schema [ColumnType],
    ) -> Result<AsyncPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_layout(sql, parameter_types, ResultLayout::Declared(columns))
            .await
    }

    /// Prepare a statement that reads its field count from each wire row.
    pub async fn prepare_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<AsyncPostgresStatement<'conn, 'schema, S>, Error> {
        self.prepare_layout(sql, parameter_types, ResultLayout::Postgres(formats.into()))
            .await
    }

    async fn prepare_layout<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        layout: ResultLayout<'schema>,
    ) -> Result<AsyncPostgresStatement<'conn, 'schema, S>, Error> {
        let (phase, message) = prepare_message(sql, parameter_types, self.database.has_prepared)?;
        self.database
            .exchange(self.buffer, phase, None, message)
            .await?;
        self.database.has_prepared = true;
        Ok(AsyncPostgresStatement {
            database: &mut self.database,
            buffer: self.buffer,
            parameter_types,
            layout,
        })
    }
}

/// A prepared PostgreSQL statement that borrows its Tokio connection.
#[must_use]
pub struct AsyncPostgresStatement<'conn, 'schema, S> {
    database: &'conn mut Database<S>,
    buffer: &'conn mut Vec<u8>,
    parameter_types: &'schema [ParamType],
    layout: ResultLayout<'schema>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncPostgresStatement<'_, '_, S> {
    /// Execute the statement with a fresh value for each parameter.
    pub async fn query(&mut self, params: &[Param<'_>]) -> Result<Response<'_>, Error> {
        validate_parameters(self.parameter_types, params)?;
        let message = encode::execute(params, self.layout)?;
        let range = self
            .database
            .exchange(
                self.buffer,
                Phase::Bind,
                self.layout.expected_count(),
                message,
            )
            .await?;
        Ok(Response::new(&self.buffer[range], self.layout))
    }
}

pub(super) fn query_message<'a>(
    sql: &'a str,
    params: &'a [Param<'a>],
    layout: ResultLayout<'a>,
) -> Result<impl Iterator<Item = Part<'a>>, Error> {
    validate_sql(sql)?;
    for param in params {
        param.validate()?;
    }
    encode::query(sql, params, layout)
}

pub(super) fn prepare_message<'a>(
    sql: &'a str,
    parameter_types: &'a [ParamType],
    close_previous: bool,
) -> Result<(Phase, impl Iterator<Item = Part<'a>>), Error> {
    validate_sql(sql)?;
    let phase = if close_previous {
        Phase::Close
    } else {
        Phase::ParsePrepare
    };
    Ok((
        phase,
        encode::prepare(sql, parameter_types, close_previous)?,
    ))
}

pub(super) struct Database<S> {
    pub(super) stream: Option<S>,
    pub(super) unread: Range<usize>,
    pub(super) has_prepared: bool,
    pub(super) transaction_status: PostgresTransactionStatus,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Database<S> {
    pub(super) async fn exchange<'message>(
        &mut self,
        buffer: &mut Vec<u8>,
        phase: Phase,
        column_count: Option<usize>,
        message: impl Iterator<Item = Part<'message>>,
    ) -> Result<Range<usize>, Error> {
        let mut transport = ExchangeTransport {
            stream: &mut self.stream,
            ready: false,
        };
        let stream = transport
            .stream
            .as_mut()
            .ok_or(Error::Protocol("PostgreSQL connection is closed"))?;
        write_message(stream, message).await?;

        let mut reader = Reader::new(buffer, std::mem::take(&mut self.unread));
        let mut exchange = Exchange::new(phase, column_count);
        loop {
            let frame = read_frame(stream, &mut reader)
                .await
                .map_err(|error| exchange.read_error(error))?;
            if let Some(response) = exchange.accept(frame)? {
                self.unread = reader.unread();
                self.transaction_status = response.status;
                transport.ready = true;
                return response.result;
            }
        }
    }
}

struct ExchangeTransport<'stream, S> {
    stream: &'stream mut Option<S>,
    ready: bool,
}

impl<S> Drop for ExchangeTransport<'_, S> {
    fn drop(&mut self) {
        if !self.ready {
            // Errors and cancellation can leave the wire protocol out of sync.
            *self.stream = None;
        }
    }
}

async fn read_frame<'reader>(
    stream: &mut (impl AsyncRead + Unpin),
    reader: &'reader mut Reader<'_>,
) -> Result<Frame<'reader>, Error> {
    loop {
        if let Some(end) = reader.frame_end()? {
            return Ok(reader.take_frame(end));
        }
        match stream.read(reader.writable()?).await {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "PostgreSQL closed the connection",
                )
                .into());
            }
            Ok(read) => reader.advance(read),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

async fn write_message<'message>(
    stream: &mut (impl AsyncWrite + Unpin),
    parts: impl Iterator<Item = Part<'message>>,
) -> io::Result<()> {
    let mut staging = [0; WRITE_CHUNK];
    let mut used = 0;
    for part in parts {
        let bytes = part.bytes();
        if bytes.len() > staging.len() - used {
            stream.write_all(&staging[..used]).await?;
            used = 0;
        }
        if bytes.len() >= staging.len() {
            stream.write_all(bytes).await?;
        } else {
            let end = used + bytes.len();
            staging[used..end].copy_from_slice(bytes);
            used = end;
        }
    }
    stream.write_all(&staging[..used]).await?;
    stream.flush().await
}
