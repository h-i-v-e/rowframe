use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::{Error, Param, ParamType, PostgresFormat, PostgresFormats, ResultLayout};

const BUFFER_CHUNK: usize = 8192;
const PROTOCOL_VERSION: [u8; 4] = 196_608_u32.to_be_bytes();
const STARTUP_OPTIONS: &[u8] = b"client_encoding\0UTF8\0\0";
const UNNAMED: &[u8] = b"\0";
const PREPARED_NAME: &[u8] = b"rowframe\0";
const EXECUTE_AND_SYNC: &[u8] = b"E\0\0\0\x09\0\0\0\0\0S\0\0\0\x04";
const SYNC: &[u8] = b"S\0\0\0\x04";

pub(crate) struct Database {
    stream: Option<UnixStream>,
    unread: Range<usize>,
    has_prepared: bool,
}

impl Database {
    pub(crate) fn connect(
        socket_path: &Path,
        user: &str,
        database: &str,
        buffer: &mut Vec<u8>,
    ) -> Result<Self, Error> {
        check_c_string(user)?;
        check_c_string(database)?;
        let length = message_length([
            PROTOCOL_VERSION.len(),
            b"user\0".len(),
            user.len(),
            1,
            b"database\0".len(),
            database.len(),
            1,
            STARTUP_OPTIONS.len(),
        ])?;
        let mut stream = UnixStream::connect(socket_path)?;
        let mut writer = Writer::new(&mut stream);
        writer.bytes(&length.to_be_bytes())?;
        writer.bytes(&PROTOCOL_VERSION)?;
        writer.bytes(b"user\0")?;
        writer.c_string(user)?;
        writer.bytes(b"database\0")?;
        writer.c_string(database)?;
        writer.bytes(STARTUP_OPTIONS)?;
        writer.flush()?;

        let mut reader = Reader::new(&mut stream, buffer, 0..0);
        read_startup(&mut reader)?;
        let unread = reader.unread();
        Ok(Self {
            stream: Some(stream),
            unread,
            has_prepared: false,
        })
    }

    pub(crate) fn query(
        &mut self,
        buffer: &mut Vec<u8>,
        sql: &str,
        params: &[Param<'_>],
        layout: ResultLayout<'_>,
    ) -> Result<Range<usize>, Error> {
        let parse = Parse::new(UNNAMED, sql, params.len())?;
        let bind = Bind::new(UNNAMED, params, layout)?;
        self.exchange(
            buffer,
            Phase::ParseQuery,
            layout.expected_count(),
            |writer| {
                parse.write(writer, params.iter().map(|param| param.param_type().oid()))?;
                bind.write(writer)?;
                writer.bytes(EXECUTE_AND_SYNC)
            },
        )
    }

    pub(crate) fn prepare(
        &mut self,
        buffer: &mut Vec<u8>,
        sql: &str,
        parameter_types: &[ParamType],
    ) -> Result<Statement<'_>, Error> {
        let parse = Parse::new(PREPARED_NAME, sql, parameter_types.len())?;
        let close_previous = self.has_prepared;
        let phase = if close_previous {
            Phase::Close
        } else {
            Phase::ParsePrepare
        };
        self.exchange(buffer, phase, None, |writer| {
            if close_previous {
                writer.header(b'C', 4 + 1 + PREPARED_NAME.len() as i32)?;
                writer.bytes(b"S")?;
                writer.bytes(PREPARED_NAME)?;
            }
            parse.write(writer, parameter_types.iter().copied().map(ParamType::oid))?;
            writer.bytes(SYNC)
        })?;
        self.has_prepared = true;
        Ok(Statement { database: self })
    }

    fn exchange(
        &mut self,
        buffer: &mut Vec<u8>,
        phase: Phase,
        column_count: Option<usize>,
        write: impl FnOnce(&mut Writer<'_>) -> io::Result<()>,
    ) -> Result<Range<usize>, Error> {
        let stream = self
            .stream
            .as_mut()
            .ok_or(Error::Protocol("PostgreSQL connection is closed"))?;
        let mut writer = Writer::new(stream);
        if let Err(error) = write(&mut writer).and_then(|()| writer.flush()) {
            self.stream = None;
            return Err(error.into());
        }

        let mut reader = Reader::new(stream, buffer, self.unread.clone());
        match read_exchange(&mut reader, phase, column_count) {
            Ok(response) => {
                self.unread = reader.unread();
                response
            }
            Err(error) => {
                self.stream = None;
                Err(error)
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
        let bind = Bind::new(PREPARED_NAME, params, layout)?;
        self.database
            .exchange(buffer, Phase::Bind, layout.expected_count(), |writer| {
                bind.write(writer)?;
                writer.bytes(EXECUTE_AND_SYNC)
            })
    }
}

fn check_c_string(value: &str) -> Result<(), Error> {
    if value.as_bytes().contains(&0) {
        return Err(Error::InvalidInput("PostgreSQL string contains a NUL"));
    }
    Ok(())
}

fn message_length(parts: impl IntoIterator<Item = usize>) -> Result<i32, Error> {
    parts
        .into_iter()
        .try_fold(4_usize, usize::checked_add)
        .and_then(|length| i32::try_from(length).ok())
        .ok_or(Error::InvalidInput("PostgreSQL message is too large"))
}

fn parameter_count(count: usize) -> Result<u16, Error> {
    u16::try_from(count).map_err(|_| Error::InvalidInput("too many PostgreSQL parameters"))
}

struct Parse<'a> {
    name: &'static [u8],
    sql: &'a str,
    length: i32,
    count: [u8; 2],
}

impl<'a> Parse<'a> {
    fn new(name: &'static [u8], sql: &'a str, count: usize) -> Result<Self, Error> {
        let count_bytes = parameter_count(count)?.to_be_bytes();
        Ok(Self {
            name,
            sql,
            length: message_length([name.len(), sql.len(), 1, 2, count * 4])?,
            count: count_bytes,
        })
    }

    fn write(&self, writer: &mut Writer<'_>, oids: impl Iterator<Item = u32>) -> io::Result<()> {
        writer.header(b'P', self.length)?;
        writer.bytes(self.name)?;
        writer.c_string(self.sql)?;
        writer.bytes(&self.count)?;
        for oid in oids {
            writer.bytes(&oid.to_be_bytes())?;
        }
        Ok(())
    }
}

impl PostgresFormat {
    fn parameter(param: &Param<'_>) -> Self {
        match param {
            Param::Null | Param::TypedText { .. } => Self::Text,
            _ => Self::Binary,
        }
    }

    fn bytes(self) -> [u8; 2] {
        match self {
            Self::Text => [0, 0],
            Self::Binary => [0, 1],
        }
    }
}

enum FormatCodes {
    DefaultText,
    AllBinary,
    PerField(u16),
}

impl FormatCodes {
    fn new(count: u16, mut formats: impl Iterator<Item = PostgresFormat>) -> Self {
        match formats.next() {
            Some(first) if formats.any(|format| format != first) => Self::PerField(count),
            Some(PostgresFormat::Binary) => Self::AllBinary,
            _ => Self::DefaultText,
        }
    }

    fn count(&self) -> u16 {
        match self {
            Self::DefaultText => 0,
            Self::AllBinary => 1,
            Self::PerField(count) => *count,
        }
    }

    fn len(&self) -> usize {
        2 + 2 * usize::from(self.count())
    }

    fn write(
        &self,
        writer: &mut Writer<'_>,
        formats: impl Iterator<Item = PostgresFormat>,
    ) -> io::Result<()> {
        writer.bytes(&self.count().to_be_bytes())?;
        match self {
            Self::DefaultText => Ok(()),
            Self::AllBinary => writer.bytes(&PostgresFormat::Binary.bytes()),
            Self::PerField(_) => {
                for format in formats {
                    writer.bytes(&format.bytes())?;
                }
                Ok(())
            }
        }
    }
}

struct Bind<'a> {
    name: &'static [u8],
    params: &'a [Param<'a>],
    result_column_formats: &'a [PostgresFormat],
    param_formats: FormatCodes,
    result_formats: FormatCodes,
    length: i32,
    count: [u8; 2],
}

impl<'a> Bind<'a> {
    fn new(
        name: &'static [u8],
        params: &'a [Param<'a>],
        layout: ResultLayout<'a>,
    ) -> Result<Self, Error> {
        let count = parameter_count(params.len())?;
        let param_formats = FormatCodes::new(count, params.iter().map(PostgresFormat::parameter));
        let column_count = u16::try_from(layout.expected_count().unwrap_or(0))
            .map_err(|_| Error::InvalidInput("too many PostgreSQL result columns"))?;
        let (result_formats, result_column_formats): (_, &[_]) = match layout {
            ResultLayout::Declared([])
            | ResultLayout::Postgres(PostgresFormats::Uniform(PostgresFormat::Text)) => {
                (FormatCodes::DefaultText, &[])
            }
            ResultLayout::Declared(_)
            | ResultLayout::Postgres(PostgresFormats::Uniform(PostgresFormat::Binary)) => {
                (FormatCodes::AllBinary, &[])
            }
            ResultLayout::Postgres(PostgresFormats::PerColumn(formats)) => {
                (FormatCodes::PerField(column_count), formats)
            }
        };
        let body = [
            UNNAMED.len(),
            name.len(),
            param_formats.len(),
            2,
            result_formats.len(),
        ]
        .into_iter()
        .chain(params.iter().flat_map(|param| {
            let length = match param {
                Param::Null
                | Param::TypedText { value: None, .. }
                | Param::TypedBinary { value: None, .. } => 0,
                Param::Bool(_) => 1,
                Param::I16(_) => 2,
                Param::I32(_) | Param::F32(_) => 4,
                Param::I64(_) | Param::F64(_) => 8,
                Param::Text(value)
                | Param::TypedText {
                    value: Some(value), ..
                } => value.len(),
                Param::Blob(value)
                | Param::TypedBinary {
                    value: Some(value), ..
                } => value.len(),
            };
            [4, length]
        }));
        Ok(Self {
            name,
            params,
            result_column_formats,
            param_formats,
            result_formats,
            length: message_length(body)?,
            count: count.to_be_bytes(),
        })
    }

    fn write(&self, writer: &mut Writer<'_>) -> io::Result<()> {
        writer.header(b'B', self.length)?;
        writer.bytes(UNNAMED)?;
        writer.bytes(self.name)?;
        self.param_formats
            .write(writer, self.params.iter().map(PostgresFormat::parameter))?;
        writer.bytes(&self.count)?;
        for param in self.params {
            match param {
                Param::Null
                | Param::TypedText { value: None, .. }
                | Param::TypedBinary { value: None, .. } => {
                    writer.bytes(&(-1_i32).to_be_bytes())?
                }
                Param::I16(value) => writer.parameter(&value.to_be_bytes())?,
                Param::I32(value) => writer.parameter(&value.to_be_bytes())?,
                Param::I64(value) => writer.parameter(&value.to_be_bytes())?,
                Param::F32(value) => writer.parameter(&value.to_be_bytes())?,
                Param::F64(value) => writer.parameter(&value.to_be_bytes())?,
                Param::Bool(value) => writer.parameter(&[u8::from(*value)])?,
                Param::Text(value)
                | Param::TypedText {
                    value: Some(value), ..
                } => {
                    writer.parameter(value.as_bytes())?;
                }
                Param::Blob(value)
                | Param::TypedBinary {
                    value: Some(value), ..
                } => {
                    writer.parameter(value)?;
                }
            }
        }
        self.result_formats
            .write(writer, self.result_column_formats.iter().copied())
    }
}

struct Writer<'a> {
    stream: &'a mut UnixStream,
    buffer: [u8; BUFFER_CHUNK],
    used: usize,
}

impl<'a> Writer<'a> {
    fn new(stream: &'a mut UnixStream) -> Self {
        Self {
            stream,
            buffer: [0; BUFFER_CHUNK],
            used: 0,
        }
    }

    fn bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > self.buffer.len() - self.used {
            self.flush()?;
        }
        if bytes.len() >= self.buffer.len() {
            return self.stream.write_all(bytes);
        }
        let end = self.used + bytes.len();
        self.buffer[self.used..end].copy_from_slice(bytes);
        self.used = end;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.write_all(&self.buffer[..self.used])?;
        self.used = 0;
        Ok(())
    }

    fn header(&mut self, tag: u8, length: i32) -> io::Result<()> {
        self.bytes(&[tag])?;
        self.bytes(&length.to_be_bytes())
    }

    fn c_string(&mut self, value: &str) -> io::Result<()> {
        self.bytes(value.as_bytes())?;
        self.bytes(&[0])
    }

    fn parameter(&mut self, value: &[u8]) -> io::Result<()> {
        // Bind validates the total message length before writing any of it.
        self.bytes(&(value.len() as i32).to_be_bytes())?;
        self.bytes(value)
    }
}

struct Reader<'a> {
    stream: &'a mut UnixStream,
    buffer: &'a mut Vec<u8>,
    cursor: usize,
    available: usize,
}

struct Frame<'a> {
    start: usize,
    tag: u8,
    body: &'a [u8],
}

impl<'a> Reader<'a> {
    fn new(stream: &'a mut UnixStream, buffer: &'a mut Vec<u8>, unread: Range<usize>) -> Self {
        let available = unread.len();
        if available != 0 {
            buffer.copy_within(unread, 0);
        }
        Self {
            stream,
            buffer,
            cursor: 0,
            available,
        }
    }

    fn next(&mut self) -> Result<Frame<'_>, Error> {
        let start = self.cursor;
        let size_offset = start + 1;
        let body_start = size_offset + 4;
        self.fill(body_start)?;
        let length = i32::from_be_bytes(
            self.buffer[size_offset..body_start]
                .try_into()
                .expect("PostgreSQL length is four bytes"),
        );
        if length < 4 {
            return Err(Error::Protocol("invalid PostgreSQL frame length"));
        }
        let end = size_offset
            .checked_add(length as usize)
            .ok_or(Error::Protocol("PostgreSQL frame length overflows"))?;
        self.fill(end)?;
        self.cursor = end;
        Ok(Frame {
            start,
            tag: self.buffer[start],
            body: &self.buffer[body_start..end],
        })
    }

    fn unread(&self) -> Range<usize> {
        self.cursor..self.available
    }

    fn fill(&mut self, needed: usize) -> Result<(), Error> {
        while self.available < needed {
            if self.available == self.buffer.len() {
                let growth = self.available.max(BUFFER_CHUNK);
                if self.available == self.buffer.capacity() {
                    self.buffer.try_reserve(growth)?;
                }
                let spare = self.buffer.capacity() - self.available;
                self.buffer.resize(self.available + growth.min(spare), 0);
            }
            // Limit each read to initialized storage while keeping read-ahead for the next frame.
            match self.stream.read(&mut self.buffer[self.available..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "PostgreSQL closed the connection",
                    )
                    .into());
                }
                Ok(read) => self.available += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

fn read_startup(reader: &mut Reader<'_>) -> Result<(), Error> {
    let mut authenticated = false;
    loop {
        let frame = reader.next()?;
        match frame.tag {
            b'R' if frame.body == [0; 4] && !authenticated => authenticated = true,
            b'R' if frame.body.len() >= 4 && !authenticated => {
                return Err(Error::Unsupported(
                    "PostgreSQL server requested an unsupported authentication method",
                ));
            }
            b'S' if authenticated => read_parameter_status(frame.body)?,
            b'K' if authenticated && frame.body.len() == 8 => {}
            b'N' => {}
            b'E' => return Err(read_server_error(frame.body)?),
            b'Z' if authenticated => return check_ready(frame.body),
            _ => return Err(Error::Protocol("unexpected PostgreSQL startup frame")),
        }
    }
}

enum Phase {
    Close,
    ParsePrepare,
    ParseQuery,
    Bind,
    Execute,
    Ready,
}

fn read_exchange(
    reader: &mut Reader<'_>,
    mut phase: Phase,
    expected_columns: Option<usize>,
) -> Result<Result<Range<usize>, Error>, Error> {
    // Only a complete exchange can return a reusable query or server error.
    let mut server_error = None;
    let mut result_error = None;
    loop {
        let frame = match reader.next() {
            Ok(frame) => frame,
            Err(Error::Io(error)) => return Err(server_error.unwrap_or_else(|| error.into())),
            Err(error) => return Err(error),
        };

        match frame.tag {
            // PostgreSQL may send these asynchronously alongside any response.
            b'N' | b'A' => continue,
            b'S' => {
                read_parameter_status(frame.body)?;
                continue;
            }
            b'E' if server_error.is_none() => {
                server_error = Some(read_server_error(frame.body)?);
                continue;
            }
            b'Z' => {
                check_ready(frame.body)?;
                if let Some(error) = server_error {
                    return Ok(Err(error));
                }
                if !matches!(phase, Phase::Ready) {
                    return Err(Error::Protocol("incomplete PostgreSQL response"));
                }
                return Ok(result_error.map_or_else(|| Ok(0..frame.start), Err));
            }
            _ if server_error.is_some() => {
                return Err(Error::Protocol("unexpected frame after PostgreSQL error"));
            }
            b'G' | b'H' | b'W' => return Err(Error::Unsupported("PostgreSQL COPY")),
            _ => {}
        }

        phase = match (phase, frame.tag, frame.body) {
            (Phase::Close, b'3', []) => Phase::ParsePrepare,
            (Phase::ParsePrepare, b'1', []) => Phase::Ready,
            (Phase::ParseQuery, b'1', []) => Phase::Bind,
            (Phase::Bind, b'2', []) => Phase::Execute,
            (Phase::Execute, b'D', body) => {
                let count = data_row_column_count(body)?;
                if let Some(expected) = expected_columns.filter(|&expected| expected != count) {
                    result_error.get_or_insert(Error::ColumnCount {
                        expected,
                        actual: count,
                    });
                }
                Phase::Execute
            }
            (Phase::Execute, b'C', body)
                if c_string(body).is_some_and(|(_, rest)| rest.is_empty()) =>
            {
                Phase::Ready
            }
            (Phase::Execute, b'I', []) => {
                result_error = Some(Error::InvalidInput("SQL must contain one statement"));
                Phase::Ready
            }
            _ => return Err(Error::Protocol("unexpected PostgreSQL query frame")),
        };
    }
}

fn data_row_column_count(body: &[u8]) -> Result<usize, Error> {
    let [high, low, ..] = body else {
        return Err(Error::Protocol("truncated PostgreSQL DataRow"));
    };
    let count = usize::from(u16::from_be_bytes([*high, *low]));
    if body.len() < 2 + 4 * count {
        return Err(Error::Protocol("truncated PostgreSQL DataRow"));
    }
    Ok(count)
}

fn check_ready(body: &[u8]) -> Result<(), Error> {
    match body {
        [b'I' | b'T' | b'E'] => Ok(()),
        _ => Err(Error::Protocol("invalid PostgreSQL ReadyForQuery")),
    }
}

fn c_string(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = bytes.iter().position(|byte| *byte == 0)?;
    Some((&bytes[..end], &bytes[end + 1..]))
}

fn read_parameter_status(body: &[u8]) -> Result<(), Error> {
    let (name, remainder) =
        c_string(body).ok_or(Error::Protocol("invalid PostgreSQL ParameterStatus"))?;
    let (value, []) =
        c_string(remainder).ok_or(Error::Protocol("invalid PostgreSQL ParameterStatus"))?
    else {
        return Err(Error::Protocol("invalid PostgreSQL ParameterStatus"));
    };
    if name == b"client_encoding" && value != b"UTF8" {
        return Err(Error::Unsupported(
            "PostgreSQL client encoding must be UTF8",
        ));
    }
    Ok(())
}

fn read_server_error(mut body: &[u8]) -> Result<Error, Error> {
    let mut sqlstate = None;
    while let Some((&field, rest)) = body.split_first() {
        if field == 0 {
            return if rest.is_empty() {
                Ok(Error::Postgres { sqlstate })
            } else {
                Err(Error::Protocol("trailing PostgreSQL ErrorResponse bytes"))
            };
        }
        let (value, rest) =
            c_string(rest).ok_or(Error::Protocol("invalid PostgreSQL ErrorResponse"))?;
        if field == b'C' {
            sqlstate = Some(
                value
                    .try_into()
                    .map_err(|_| Error::Protocol("invalid PostgreSQL SQLSTATE"))?,
            );
        }
        body = rest;
    }
    Err(Error::Protocol("unterminated PostgreSQL ErrorResponse"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ColumnType;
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
            stream: Some(socket),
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
    fn mixed_formats_encode_explicit_oids_and_borrowed_values() {
        let (mut socket, mut server) = UnixStream::pair().unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let params = [
            Param::TypedText {
                ty: ParamType::Numeric,
                value: Some("1.2"),
            },
            Param::TypedBinary {
                ty: ParamType::Boolean,
                value: Some(b"\x01"),
            },
            Param::TypedText {
                ty: ParamType::Text,
                value: None,
            },
        ];
        let formats = [
            PostgresFormat::Text,
            PostgresFormat::Binary,
            PostgresFormat::Text,
        ];
        let mut writer = Writer::new(&mut socket);
        Parse::new(UNNAMED, "select $1, $2, $3", params.len())
            .unwrap()
            .write(
                &mut writer,
                params.iter().map(|param| param.param_type().oid()),
            )
            .unwrap();
        Bind::new(
            UNNAMED,
            &params,
            ResultLayout::Postgres(PostgresFormats::PerColumn(&formats)),
        )
        .unwrap()
        .write(&mut writer)
        .unwrap();
        writer.flush().unwrap();

        const EXPECTED: &[u8] =
            b"P\0\0\0\x25\0select $1, $2, $3\0\0\x03\0\0\x06\xa4\0\0\0\x10\0\0\0\x19\
            B\0\0\0\x28\0\0\0\x03\0\0\0\x01\0\0\0\x03\
            \0\0\0\x031.2\0\0\0\x01\x01\xff\xff\xff\xff\
            \0\x03\0\0\0\x01\0\0";
        let mut written = [0; EXPECTED.len()];
        server.read_exact(&mut written).unwrap();
        assert_eq!(written, EXPECTED);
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
            stream: Some(socket),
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
