use std::io::{self, Read, Write};
#[cfg(feature = "postgres-tcp")]
use std::net::{TcpStream, ToSocketAddrs};
use std::ops::Range;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::Path;

#[cfg(feature = "postgres-tls")]
use crate::PostgresTlsConfig;
use crate::{Error, Param, ParamType, PostgresCredentials, ResultLayout};

use super::auth::{Startup, StartupAction};
use super::encode::{self, Part};
use super::receive::{CompletedExchange, Exchange, Frame, Phase, Reader};
#[cfg(feature = "postgres-tls")]
use super::tls;

const WRITE_CHUNK: usize = 8192;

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

pub(crate) struct Database {
    stream: Option<Transport>,
    unread: Range<usize>,
    has_prepared: bool,
}

impl Database {
    #[cfg(unix)]
    pub(crate) fn connect(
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
    pub(crate) fn connect_tcp(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        buffer: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        let parts = encode::startup(credentials)?;
        let stream = Transport::Tcp(connect_tcp(addr)?);
        Self::start(stream, buffer, credentials, false, None, parts)
    }

    #[cfg(feature = "postgres-tls")]
    pub(crate) fn connect_tls(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        tls_config: &PostgresTlsConfig,
        buffer: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        let parts = encode::startup(credentials)?;
        let server_name = tls::server_name(server_name)?;
        let mut connection =
            rustls::ClientConnection::new(tls_config.rustls(), server_name).map_err(Error::Tls)?;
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
            let frame = read_frame(&mut stream, &mut reader)?;
            match startup.accept(frame)? {
                StartupAction::Continue => {}
                StartupAction::Ready(_status) => {
                    return Ok(Self {
                        stream: Some(stream),
                        unread: reader.unread(),
                        has_prepared: false,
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

    pub(crate) fn query(
        &mut self,
        buffer: &mut Vec<u8>,
        sql: &str,
        params: &[Param<'_>],
        layout: ResultLayout<'_>,
    ) -> Result<Range<usize>, Error> {
        let parts = encode::query(sql, params, layout)?;
        self.exchange(buffer, Phase::ParseQuery, layout.expected_count(), parts)
    }

    pub(crate) fn prepare(
        &mut self,
        buffer: &mut Vec<u8>,
        sql: &str,
        parameter_types: &[ParamType],
    ) -> Result<Statement<'_>, Error> {
        let close_previous = self.has_prepared;
        let parts = encode::prepare(sql, parameter_types, close_previous)?;
        let phase = if close_previous {
            Phase::Close
        } else {
            Phase::ParsePrepare
        };
        self.exchange(buffer, phase, None, parts)?;
        self.has_prepared = true;
        Ok(Statement { database: self })
    }

    fn exchange<'a>(
        &mut self,
        buffer: &mut Vec<u8>,
        phase: Phase,
        column_count: Option<usize>,
        parts: impl Iterator<Item = Part<'a>>,
    ) -> Result<Range<usize>, Error> {
        let mut stream = self
            .stream
            .take()
            .ok_or(Error::Protocol("PostgreSQL connection is closed"))?;
        write_parts(&mut stream, parts)?;

        let mut reader = Reader::new(buffer, std::mem::take(&mut self.unread));
        let mut exchange = Exchange::new(phase, column_count);
        loop {
            let frame =
                read_frame(&mut stream, &mut reader).map_err(|error| exchange.read_error(error))?;
            if let Some(CompletedExchange {
                status: _status,
                result,
            }) = exchange.accept(frame)?
            {
                self.unread = reader.unread();
                self.stream = Some(stream);
                return result;
            }
        }
    }
}

pub(crate) struct Statement<'db> {
    database: &'db mut Database,
}

impl Statement<'_> {
    pub(crate) fn query(
        &mut self,
        buffer: &mut Vec<u8>,
        params: &[Param<'_>],
        layout: ResultLayout<'_>,
    ) -> Result<Range<usize>, Error> {
        let parts = encode::execute(params, layout)?;
        self.database
            .exchange(buffer, Phase::Bind, layout.expected_count(), parts)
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

fn read_frame<'a>(stream: &mut Transport, reader: &'a mut Reader<'_>) -> Result<Frame<'a>, Error> {
    loop {
        if let Some(end) = reader.frame_end()? {
            return Ok(reader.take_frame(end));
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
    use crate::{ColumnType, PostgresFormat, PostgresFormats};

    const EXECUTE_AND_SYNC: &[u8] = b"E\0\0\0\x09\0\0\0\0\0S\0\0\0\x04";
    use std::time::Duration;

    #[test]
    fn one_off_queries_omit_describe_and_reuse_the_socket_after_a_server_error() {
        let (socket, mut server) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut database = Database {
            stream: Some(Transport::Unix(socket)),
            unread: 0..0,
            has_prepared: false,
        };
        let mut buffer = Vec::with_capacity(128);
        let capacity = buffer.capacity();
        let params = [Param::I64(42)];
        let layout = ResultLayout::Declared(&[ColumnType::I64]);

        server
            .write_all(b"E\0\0\0\x13SERROR\0C42601\0\0Z\0\0\0\x05IN\0\0\0\x05\0")
            .unwrap();
        assert!(matches!(
            database.query(&mut buffer, "SELECT $1", &params, layout),
            Err(Error::Postgres { sqlstate: Some(code) }) if &code == b"42601"
        ));

        const ROW: &[u8] = b"D\0\0\0\x12\0\x01\0\0\0\x08\0\0\0\0\0\0\0\x2a";
        server.write_all(b"1\0\0\0\x042\0\0\0\x04").unwrap();
        server.write_all(ROW).unwrap();
        server
            .write_all(b"C\0\0\0\x0dSELECT 1\0Z\0\0\0\x05I")
            .unwrap();
        let range = database
            .query(&mut buffer, "SELECT $1", &params, layout)
            .unwrap();
        assert!(buffer[range].windows(ROW.len()).any(|bytes| bytes == ROW));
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
        let mut database = Database {
            stream: Some(Transport::Unix(socket)),
            unread: 0..0,
            has_prepared: false,
        };
        let mut buffer = Vec::new();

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
            let range = database
                .query(
                    &mut buffer,
                    "SELECT 1, 2",
                    &[],
                    ResultLayout::Postgres(PostgresFormats::Uniform(format)),
                )
                .unwrap();
            assert!(buffer[range].windows(row.len()).any(|bytes| bytes == row));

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
