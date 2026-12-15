use std::io::{self, Read, Write};
#[cfg(feature = "postgres-tcp")]
use std::net::{TcpStream, ToSocketAddrs};
use std::ops::Range;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::Path;

#[cfg(feature = "postgres-tls")]
use super::PostgresTlsConfig;
use super::param::Parameters;
use super::transaction_control::BEGIN_COMMAND_LEN;
use super::{
    BlockingTransaction, ExecuteResult, ParamType, PostgresCredentials, PostgresFormat,
    PostgresFormats, PostgresTransactionStatus, ToSql, TransactionOptions,
};
use crate::{Connection, Error, Response, Statement};

#[cfg(any(feature = "postgres-tls", all(test, unix)))]
use super::PostgresError;
use super::auth::{Startup, StartupAction};
use super::encode::{self, Part};
use super::receive::{
    CompletedExchange, Exchange, ExchangeOutput, Frame, Phase, Reader, ResultMode,
};
#[cfg(feature = "postgres-tls")]
use super::tls;
use super::{prepare_message, query_message};

const WRITE_CHUNK: usize = 8192;

/// A blocking PostgreSQL connection with a caller-owned receive buffer.
#[must_use]
pub struct PostgresConnection<'buffer> {
    database: Database,
    buffer: &'buffer mut Vec<u8>,
    parameter_buffer: Vec<u8>,
}

impl<'buffer> PostgresConnection<'buffer> {
    /// Connect over a Unix-domain socket using local peer or trust authentication.
    /// `socket_path` names the socket file itself.
    #[cfg(unix)]
    pub fn connect_unix(
        socket_path: impl AsRef<Path>,
        user: &str,
        database: &str,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let database = Database::connect_unix(socket_path.as_ref(), user, database, buffer)?;
        Ok(Self {
            database,
            buffer,
            parameter_buffer: Vec::new(),
        })
    }

    /// Connect over plain TCP with SCRAM or MD5 authentication.
    #[cfg(feature = "postgres-tcp")]
    pub fn connect_tcp(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let database = Database::connect_tcp(addr, credentials, buffer)?;
        Ok(Self {
            database,
            buffer,
            parameter_buffer: Vec::new(),
        })
    }

    /// Connect over verified TLS. The certificate must match `server_name`
    /// and chain to a root in `tls_config`.
    #[cfg(feature = "postgres-tls")]
    pub fn connect_tls(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        tls_config: &PostgresTlsConfig,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let database = Database::connect_tls(addr, server_name, credentials, tls_config, buffer)?;
        Ok(Self {
            database,
            buffer,
            parameter_buffer: Vec::new(),
        })
    }

    /// Return whether the local connection has closed.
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

    /// Begin a transaction that exclusively borrows this connection.
    pub fn begin(&mut self) -> Result<BlockingTransaction<'_, 'buffer>, Error> {
        BlockingTransaction::start(self, "BEGIN")
    }

    /// Begin a transaction with explicit isolation or access settings.
    pub fn begin_with(
        &mut self,
        options: TransactionOptions,
    ) -> Result<BlockingTransaction<'_, 'buffer>, Error> {
        let mut buffer = [0; BEGIN_COMMAND_LEN];
        BlockingTransaction::start(self, options.begin_sql(&mut buffer))
    }

    pub(super) fn discard(&mut self) {
        self.database.stream = None;
        self.database.unread = 0..0;
        self.database.has_prepared = false;
    }

    /// Execute a query with the field count read from each wire row.
    ///
    /// Use [`PostgresFormats::PerColumn`] to choose formats individually.
    pub fn query_raw<'query>(
        &'query mut self,
        sql: &str,
        params: &[&dyn ToSql],
        formats: impl Into<PostgresFormats<'query>>,
    ) -> Result<Response<'query>, Error> {
        let formats = formats.into();
        let output = self.run(
            sql,
            params,
            formats,
            ResultMode::Rows(formats.expected_count()),
        )?;
        Ok(Response::new(&self.buffer[output.rows], formats))
    }

    /// Execute one SQL statement and return the row count reported by PostgreSQL.
    pub fn execute(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<ExecuteResult, Error> {
        self.run(
            sql,
            params,
            PostgresFormat::Binary.into(),
            ResultMode::Command,
        )?
        .command()
    }

    /// Execute a SQL script using PostgreSQL's simple query protocol.
    ///
    /// PostgreSQL parses the statement boundaries. Bind parameters are unavailable
    /// and any returned rows are discarded. A server error is returned after the
    /// connection is synchronized.
    pub fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        let parts = encode::simple_query(sql)?;
        self.database.exchange(
            self.buffer,
            Phase::SimpleQuery { completed: false },
            ResultMode::Discard,
            parts,
        )?;
        Ok(())
    }

    fn run(
        &mut self,
        sql: &str,
        params: &[&dyn ToSql],
        formats: PostgresFormats<'_>,
        mode: ResultMode,
    ) -> Result<ExchangeOutput, Error> {
        let params = Parameters::new(params, None, &mut self.parameter_buffer)?;
        let parts = query_message(sql, params.as_slice(), &self.parameter_buffer, formats)?;
        self.database
            .exchange(self.buffer, Phase::ParseQuery, mode, parts)
    }

    /// Prepare with server-inferred parameter types and custom result formats.
    ///
    /// Binary bind values must match the types inferred by PostgreSQL.
    pub fn prepare_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<PostgresStatement<'conn, 'schema>, Error> {
        self.prepare_with(sql, None, formats.into())
    }

    /// Prepare with declared parameter types and custom result formats.
    ///
    /// Supply one type per parameter, using [`ParamType::Infer`] for server inference.
    pub fn prepare_typed_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<PostgresStatement<'conn, 'schema>, Error> {
        self.prepare_with(sql, Some(parameter_types), formats.into())
    }

    fn prepare_with<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: Option<&'schema [ParamType]>,
        formats: PostgresFormats<'schema>,
    ) -> Result<PostgresStatement<'conn, 'schema>, Error> {
        self.database
            .prepare(self.buffer, sql, parameter_types.unwrap_or_default())?;
        Ok(PostgresStatement {
            database: &mut self.database,
            buffer: self.buffer,
            parameter_buffer: &mut self.parameter_buffer,
            parameter_types,
            formats,
        })
    }
}

impl Connection for PostgresConnection<'_> {
    type Parameter<'a> = dyn ToSql + 'a;
    type ParameterType = ParamType;

    type Statement<'conn, 'schema>
        = PostgresStatement<'conn, 'schema>
    where
        Self: 'conn;

    fn query<'query>(
        &'query mut self,
        sql: &str,
        params: &[&dyn ToSql],
    ) -> Result<Response<'query>, Error> {
        self.query_raw(sql, params, PostgresFormat::Binary)
    }

    fn prepare(&mut self, sql: &str) -> Result<PostgresStatement<'_, 'static>, Error> {
        self.prepare_raw(sql, PostgresFormat::Binary)
    }

    fn prepare_typed<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
    ) -> Result<PostgresStatement<'conn, 'schema>, Error> {
        self.prepare_typed_raw(sql, parameter_types, PostgresFormat::Binary)
    }
}

/// A prepared statement that borrows a blocking PostgreSQL connection.
#[must_use]
pub struct PostgresStatement<'conn, 'schema> {
    database: &'conn mut Database,
    buffer: &'conn mut Vec<u8>,
    parameter_buffer: &'conn mut Vec<u8>,
    parameter_types: Option<&'schema [ParamType]>,
    formats: PostgresFormats<'schema>,
}

impl PostgresStatement<'_, '_> {
    /// Execute the statement and return the row count reported by PostgreSQL.
    pub fn execute(&mut self, params: &[&dyn ToSql]) -> Result<ExecuteResult, Error> {
        self.run(params, PostgresFormat::Binary.into(), ResultMode::Command)?
            .command()
    }

    fn run(
        &mut self,
        params: &[&dyn ToSql],
        formats: PostgresFormats<'_>,
        mode: ResultMode,
    ) -> Result<ExchangeOutput, Error> {
        let params = Parameters::new(params, self.parameter_types, self.parameter_buffer)?;
        let parts = encode::execute(params.as_slice(), self.parameter_buffer, formats)?;
        self.database
            .exchange(self.buffer, Phase::Bind, mode, parts)
    }
}

impl Statement for PostgresStatement<'_, '_> {
    type Parameter<'a> = dyn ToSql + 'a;

    fn query(&mut self, params: &[&dyn ToSql]) -> Result<Response<'_>, Error> {
        let output = self.run(
            params,
            self.formats,
            ResultMode::Rows(self.formats.expected_count()),
        )?;
        Ok(Response::new(&self.buffer[output.rows], self.formats))
    }
}

enum Transport {
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(feature = "postgres-tcp")]
    Tcp(TcpStream),
    #[cfg(feature = "postgres-tls")]
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Transport {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buffer),
            #[cfg(feature = "postgres-tcp")]
            Self::Tcp(stream) => stream.read(buffer),
            #[cfg(feature = "postgres-tls")]
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for Transport {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buffer),
            #[cfg(feature = "postgres-tcp")]
            Self::Tcp(stream) => stream.write(buffer),
            #[cfg(feature = "postgres-tls")]
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
            #[cfg(feature = "postgres-tcp")]
            Self::Tcp(stream) => stream.flush(),
            #[cfg(feature = "postgres-tls")]
            Self::Tls(stream) => stream.flush(),
        }
    }
}

struct Database {
    stream: Option<Transport>,
    unread: Range<usize>,
    has_prepared: bool,
    transaction_status: PostgresTransactionStatus,
}

impl Database {
    #[cfg(unix)]
    fn connect_unix(
        socket_path: &Path,
        user: &str,
        database: &str,
        buffer: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        let credentials = PostgresCredentials {
            user,
            database,
            password: None,
        };
        let parts = encode::startup(credentials)?;
        let stream = Transport::Unix(UnixStream::connect(socket_path)?);
        Self::start(stream, buffer, credentials, false, None, parts)
    }

    #[cfg(feature = "postgres-tcp")]
    fn connect_tcp(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        buffer: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        let parts = encode::startup(credentials)?;
        let stream = Transport::Tcp(connect_tcp(addr)?);
        Self::start(stream, buffer, credentials, false, None, parts)
    }

    #[cfg(feature = "postgres-tls")]
    fn connect_tls(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        tls_config: &PostgresTlsConfig,
        buffer: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        let parts = encode::startup(credentials)?;
        let server_name = tls::server_name(server_name)?;
        let mut connection = rustls::ClientConnection::new(tls_config.rustls(), server_name)
            .map_err(PostgresError::Tls)?;
        let mut stream = connect_tcp(addr)?;
        stream.write_all(&tls::SSL_REQUEST)?;
        let mut response = [0];
        stream.read_exact(&mut response)?;
        tls::check_ssl_response(response[0])?;

        while connection.is_handshaking() {
            connection.complete_io(&mut stream)?;
        }
        let channel_binding = tls::channel_binding(
            connection
                .peer_certificates()
                .and_then(|certs| certs.first()),
        );
        let stream = Transport::Tls(Box::new(rustls::StreamOwned::new(connection, stream)));
        Self::start(stream, buffer, credentials, true, channel_binding, parts)
    }

    fn start<'a>(
        mut stream: Transport,
        buffer: &mut Vec<u8>,
        credentials: PostgresCredentials<'a>,
        secure: bool,
        channel_binding: Option<Vec<u8>>,
        parts: impl Iterator<Item = Part<'a>>,
    ) -> Result<Self, Error> {
        write_parts(&mut stream, parts)?;
        let mut startup = Startup::new(credentials, secure, channel_binding);
        let mut reader = Reader::new(buffer, 0..0);
        loop {
            let frame = read_frame(&mut stream, &mut reader, false)?;
            match startup.accept(frame)? {
                StartupAction::Continue => {}
                StartupAction::Ready(transaction_status) => {
                    return Ok(Self {
                        stream: Some(stream),
                        unread: reader.unread(),
                        has_prepared: false,
                        transaction_status,
                    });
                }
                StartupAction::Password {
                    bytes,
                    nul_terminate,
                } => write_parts(&mut stream, encode::password(bytes, nul_terminate)?)?,
                StartupAction::SaslInitial { mechanism, data } => {
                    write_parts(&mut stream, encode::sasl_initial(mechanism, data)?)?;
                }
            }
        }
    }

    fn prepare(
        &mut self,
        buffer: &mut Vec<u8>,
        sql: &str,
        parameter_types: &[ParamType],
    ) -> Result<(), Error> {
        let (phase, parts) = prepare_message(sql, parameter_types, self.has_prepared)?;
        self.exchange(buffer, phase, ResultMode::Rows(None), parts)?;
        self.has_prepared = true;
        Ok(())
    }

    fn exchange<'a>(
        &mut self,
        buffer: &mut Vec<u8>,
        phase: Phase,
        mode: ResultMode,
        parts: impl Iterator<Item = Part<'a>>,
    ) -> Result<ExchangeOutput, Error> {
        let mut stream = self
            .stream
            .take()
            .ok_or(Error::Protocol("PostgreSQL connection is closed"))?;
        write_parts(&mut stream, parts)?;

        let mut reader = Reader::new(buffer, std::mem::take(&mut self.unread));
        let mut exchange = Exchange::new(phase, mode);
        loop {
            let frame = read_frame(
                &mut stream,
                &mut reader,
                matches!(mode, ResultMode::Discard),
            )
            .map_err(|error| exchange.read_error(error))?;
            if let Some(CompletedExchange { status, result }) = exchange.accept(frame)? {
                self.unread = reader.unread();
                self.transaction_status = status;
                self.stream = Some(stream);
                return result;
            }
        }
    }
}

#[cfg(feature = "postgres-tcp")]
fn connect_tcp(addr: impl ToSocketAddrs) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(addr)?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

fn write_parts<'a>(
    stream: &mut Transport,
    parts: impl Iterator<Item = Part<'a>>,
) -> io::Result<()> {
    let mut scratch = [0; WRITE_CHUNK];
    let mut used = 0;
    for part in parts {
        let bytes = part.bytes();
        if bytes.len() > scratch.len() - used {
            stream.write_all(&scratch[..used])?;
            used = 0;
        }
        if bytes.len() >= scratch.len() {
            stream.write_all(bytes)?;
        } else {
            let end = used + bytes.len();
            scratch[used..end].copy_from_slice(bytes);
            used = end;
        }
    }
    stream.write_all(&scratch[..used])?;
    stream.flush()
}

fn read_frame<'a>(
    stream: &mut Transport,
    reader: &'a mut Reader<'_>,
    discard_consumed: bool,
) -> Result<Frame<'a>, Error> {
    loop {
        if let Some(end) = reader.frame_end()? {
            return Ok(reader.take_frame(end));
        }
        if discard_consumed {
            reader.reclaim_consumed();
        }
        match stream.read(reader.writable()?) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "PostgreSQL closed the connection",
                )
                .into());
            }
            Ok(read) => reader.advance(read),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const EXECUTE_AND_SYNC: &[u8] = b"E\0\0\0\x09\0\0\0\0\0S\0\0\0\x04";
    use std::time::Duration;

    #[test]
    fn blocking_commit_reports_an_unknown_outcome_when_the_server_disconnects() {
        let (socket, mut server) = UnixStream::pair().unwrap();
        for stream in [&socket, &server] {
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
        }
        let server = std::thread::spawn(move || {
            for sql in [b"BEGIN".as_slice(), b"COMMIT"] {
                for tag in b"PBES" {
                    let mut header = [0; 5];
                    server.read_exact(&mut header).unwrap();
                    assert_eq!(header[0], *tag);
                    let size = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize - 4;
                    let mut body = [0; 32];
                    server.read_exact(&mut body[..size]).unwrap();
                    if *tag == b'P' {
                        assert_eq!(&body[..size], [b"\0", sql, b"\0\0\0"].concat());
                    }
                }
                if sql == b"BEGIN" {
                    server
                        .write_all(b"1\0\0\0\x042\0\0\0\x04C\0\0\0\x0aBEGIN\0Z\0\0\0\x05T")
                        .unwrap();
                }
            }
        });

        let mut buffer = Vec::new();
        let mut connection = PostgresConnection {
            database: Database {
                stream: Some(Transport::Unix(socket)),
                unread: 0..0,
                has_prepared: false,
                transaction_status: PostgresTransactionStatus::Idle,
            },
            buffer: &mut buffer,
            parameter_buffer: Vec::new(),
        };

        let transaction = connection.begin().unwrap();
        assert!(matches!(
            transaction.commit(),
            Err(Error::Postgres(PostgresError::CommitOutcomeUnknown(_)))
        ));
        assert!(connection.is_closed());
        server.join().unwrap();
    }

    #[test]
    fn one_off_queries_omit_describe_and_reuse_the_socket_after_a_server_error() {
        let (socket, mut server) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buffer = Vec::with_capacity(128);
        let capacity = buffer.capacity();
        let mut connection = PostgresConnection {
            database: Database {
                stream: Some(Transport::Unix(socket)),
                unread: 0..0,
                has_prepared: false,
                transaction_status: PostgresTransactionStatus::Idle,
            },
            buffer: &mut buffer,
            parameter_buffer: Vec::new(),
        };

        server
            .write_all(b"E\0\0\0\x13SERROR\0C42601\0\0Z\0\0\0\x05IN\0\0\0\x05\0")
            .unwrap();
        assert!(matches!(
            connection.query("SELECT $1", &[&42_i64]),
            Err(Error::Postgres(PostgresError::Server { sqlstate: Some(code), .. })) if &code == b"42601"
        ));

        const ROW: &[u8] = b"D\0\0\0\x12\0\x01\0\0\0\x08\0\0\0\0\0\0\0\x2a";
        server.write_all(b"1\0\0\0\x042\0\0\0\x04").unwrap();
        server.write_all(ROW).unwrap();
        server
            .write_all(b"C\0\0\0\x0dSELECT 1\0Z\0\0\0\x05I")
            .unwrap();
        let response = connection.query("SELECT $1", &[&42_i64]).unwrap();
        assert_eq!(response.row_count(), 1);
        let field = response
            .rows()
            .next()
            .unwrap()
            .fields()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(i64::try_from(field).unwrap(), 42);
        assert_eq!(buffer.capacity(), capacity);

        const QUERY: &[u8] = b"P\0\0\0\x15\0SELECT $1\0\0\x01\0\0\0\x14\
            B\0\0\0\x1c\0\0\0\x01\0\x01\0\x01\0\0\0\x08\0\0\0\0\0\0\0\x2a\0\x01\0\x01\
            E\0\0\0\x09\0\0\0\0\0S\0\0\0\x04";
        let mut written = [0; QUERY.len() * 2];
        server.read_exact(&mut written).unwrap();
        assert_eq!(&written[..QUERY.len()], QUERY);
        assert_eq!(&written[QUERY.len()..], QUERY);
    }

    #[test]
    fn raw_results_request_one_format_and_accept_runtime_column_counts() {
        let (socket, mut server) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buffer = Vec::new();
        let mut connection = PostgresConnection {
            database: Database {
                stream: Some(Transport::Unix(socket)),
                unread: 0..0,
                has_prepared: false,
                transaction_status: PostgresTransactionStatus::Idle,
            },
            buffer: &mut buffer,
            parameter_buffer: Vec::new(),
        };

        let cases: [(PostgresFormat, &[u8], &[u8]); 2] = [
            (
                PostgresFormat::Text,
                b"B\0\0\0\x0c\0\0\0\0\0\0\0\0",
                b"D\0\0\0\x10\0\x02\0\0\0\x011\0\0\0\x012",
            ),
            (
                PostgresFormat::Binary,
                b"B\0\0\0\x0e\0\0\0\0\0\0\0\x01\0\x01",
                b"D\0\0\0\x16\0\x02\0\0\0\x04\0\0\0\x01\0\0\0\x04\0\0\0\x02",
            ),
        ];
        for (format, bind, row) in cases {
            server.write_all(b"1\0\0\0\x042\0\0\0\x04").unwrap();
            server.write_all(row).unwrap();
            server
                .write_all(b"C\0\0\0\x0dSELECT 1\0Z\0\0\0\x05I")
                .unwrap();
            let response = connection.query_raw("SELECT 1, 2", &[], format).unwrap();
            assert_eq!(response.row_count(), 1);
            let row = response.rows().next().unwrap();
            let mut fields = row.fields();
            for expected in [1, 2] {
                let field = fields.next().unwrap().unwrap();
                assert_eq!(field.format(), format);
                assert_eq!(i32::try_from(field).unwrap(), expected);
            }
            assert!(fields.next().is_none());

            const PARSE: &[u8] = b"P\0\0\0\x13\0SELECT 1, 2\0\0\0";
            let mut received = [0; 64];
            for expected in [PARSE, bind, EXECUTE_AND_SYNC] {
                let bytes = &mut received[..expected.len()];
                server.read_exact(bytes).unwrap();
                assert_eq!(bytes, expected);
            }
        }
    }
}
