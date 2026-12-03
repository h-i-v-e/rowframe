use std::ops::Range;

use crate::Error;

const BUFFER_CHUNK: usize = 8192;
const HEADER_LEN: usize = 5;

pub(super) struct Reader<'a> {
    buffer: &'a mut Vec<u8>,
    cursor: usize,
    available: usize,
}

pub(super) struct Frame<'a> {
    pub(super) start: usize,
    pub(super) tag: u8,
    pub(super) body: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(super) fn new(buffer: &'a mut Vec<u8>, unread: Range<usize>) -> Self {
        let available = unread.len();
        if available != 0 && unread.start != 0 {
            buffer.copy_within(unread, 0);
        }
        Self {
            buffer,
            cursor: 0,
            available,
        }
    }

    pub(super) fn frame_end(&self) -> Result<Option<usize>, Error> {
        let [_, a, b, c, d, ..] = self.buffer[self.unread()] else {
            return Ok(None);
        };
        let length = i32::from_be_bytes([a, b, c, d]);
        if length < 4 {
            return Err(Error::Protocol("invalid PostgreSQL frame length"));
        }
        let end = (self.cursor + 1)
            .checked_add(length as usize)
            .ok_or(Error::Protocol("PostgreSQL frame length overflows"))?;
        Ok((end <= self.available).then_some(end))
    }

    pub(super) fn take_frame(&mut self, end: usize) -> Frame<'_> {
        let start = self.cursor;
        self.cursor = end;
        Frame {
            start,
            tag: self.buffer[start],
            body: &self.buffer[start + HEADER_LEN..end],
        }
    }

    pub(super) fn writable(&mut self) -> Result<&mut [u8], Error> {
        if self.available == self.buffer.len() {
            let growth = self.available.max(BUFFER_CHUNK);
            if self.available == self.buffer.capacity() {
                self.buffer.try_reserve(growth)?;
            }
            let spare = self.buffer.capacity() - self.available;
            self.buffer.resize(self.available + growth.min(spare), 0);
        }
        Ok(&mut self.buffer[self.available..])
    }

    pub(super) fn advance(&mut self, read: usize) {
        debug_assert!(read <= self.buffer.len() - self.available);
        self.available += read;
    }

    pub(super) fn unread(&self) -> Range<usize> {
        self.cursor..self.available
    }
}

#[derive(Clone, Copy)]
pub(super) enum Phase {
    Close,
    ParsePrepare,
    ParseQuery,
    Bind,
    Execute,
    Ready,
}

/// Transaction status reported by PostgreSQL in `ReadyForQuery`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PostgresTransactionStatus {
    /// The session is outside a transaction.
    Idle,
    /// The session has an open transaction.
    InTransaction,
    /// The session has an open transaction that encountered an error.
    FailedTransaction,
}

pub(super) struct CompletedExchange {
    pub(super) status: PostgresTransactionStatus,
    pub(super) result: Result<Range<usize>, Error>,
}

pub(super) struct Exchange {
    phase: Phase,
    expected_columns: Option<usize>,
    server_error: Option<Error>,
    result_error: Option<Error>,
}

impl Exchange {
    pub(super) fn new(phase: Phase, expected_columns: Option<usize>) -> Self {
        Self {
            phase,
            expected_columns,
            server_error: None,
            result_error: None,
        }
    }

    // Only a complete exchange can return a reusable query or server error.
    pub(super) fn accept(&mut self, frame: Frame<'_>) -> Result<Option<CompletedExchange>, Error> {
        match frame.tag {
            // PostgreSQL may send these asynchronously alongside any response.
            b'N' | b'A' => return Ok(None),
            b'S' => {
                read_parameter_status(frame.body)?;
                return Ok(None);
            }
            b'E' if self.server_error.is_none() => {
                self.server_error = Some(read_server_error(frame.body)?);
                return Ok(None);
            }
            b'Z' => {
                let status = read_ready(frame.body)?;
                let result = if let Some(error) = self.server_error.take() {
                    Err(error)
                } else if matches!(self.phase, Phase::Ready) {
                    self.result_error
                        .take()
                        .map_or_else(|| Ok(0..frame.start), Err)
                } else {
                    return Err(Error::Protocol("incomplete PostgreSQL response"));
                };
                return Ok(Some(CompletedExchange { status, result }));
            }
            _ if self.server_error.is_some() => {
                return Err(Error::Protocol("unexpected frame after PostgreSQL error"));
            }
            b'G' | b'H' | b'W' => return Err(Error::Unsupported("PostgreSQL COPY")),
            _ => {}
        }

        self.phase = match (self.phase, frame.tag, frame.body) {
            (Phase::Close, b'3', []) => Phase::ParsePrepare,
            (Phase::ParsePrepare, b'1', []) => Phase::Ready,
            (Phase::ParseQuery, b'1', []) => Phase::Bind,
            (Phase::Bind, b'2', []) => Phase::Execute,
            (Phase::Execute, b'D', body) => {
                let count = data_row_column_count(body)?;
                if let Some(expected) = self.expected_columns.filter(|&expected| expected != count)
                {
                    self.result_error.get_or_insert(Error::ColumnCount {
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
                self.result_error = Some(Error::InvalidInput("SQL must contain one statement"));
                Phase::Ready
            }
            _ => return Err(Error::Protocol("unexpected PostgreSQL query frame")),
        };
        Ok(None)
    }

    pub(super) fn read_error(&mut self, error: Error) -> Error {
        if matches!(error, Error::Io(_)) {
            self.server_error.take().unwrap_or(error)
        } else {
            error
        }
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

pub(super) fn read_ready(body: &[u8]) -> Result<PostgresTransactionStatus, Error> {
    match body {
        b"I" => Ok(PostgresTransactionStatus::Idle),
        b"T" => Ok(PostgresTransactionStatus::InTransaction),
        b"E" => Ok(PostgresTransactionStatus::FailedTransaction),
        _ => Err(Error::Protocol("invalid PostgreSQL ReadyForQuery")),
    }
}

pub(super) fn c_string(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let end = bytes.iter().position(|byte| *byte == 0)?;
    Some((&bytes[..end], &bytes[end + 1..]))
}

pub(super) fn read_parameter_status(body: &[u8]) -> Result<(), Error> {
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

pub(super) fn read_server_error(mut body: &[u8]) -> Result<Error, Error> {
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
    use std::io;

    use super::*;

    #[test]
    fn reader_reuses_initialized_storage_for_fragmented_frames() {
        let mut buffer = Vec::with_capacity(16);
        let capacity = buffer.capacity();
        let mut reader = Reader::new(&mut buffer, 0..0);
        reader.writable().unwrap()[..3].copy_from_slice(b"Z\0\0");
        reader.advance(3);
        assert_eq!(reader.frame_end().unwrap(), None);

        reader.writable().unwrap()[..2].copy_from_slice(b"\0\x05");
        reader.advance(2);
        assert_eq!(reader.frame_end().unwrap(), None);

        reader.writable().unwrap()[..6].copy_from_slice(b"IN\0\0\0\x05");
        reader.advance(6);
        let end = reader.frame_end().unwrap().unwrap();
        let frame = reader.take_frame(end);
        assert_eq!((frame.start, frame.tag, frame.body), (0, b'Z', &b"I"[..]));
        let unread = reader.unread();
        assert_eq!(unread, 6..11);

        let mut reader = Reader::new(&mut buffer, unread);
        assert_eq!(reader.frame_end().unwrap(), None);
        reader.writable().unwrap()[0] = 0;
        reader.advance(1);
        let end = reader.frame_end().unwrap().unwrap();
        let frame = reader.take_frame(end);
        assert_eq!((frame.start, frame.tag, frame.body), (0, b'N', &[0][..]));
        assert_eq!(buffer.len(), capacity);
        assert_eq!(buffer.capacity(), capacity);
    }

    #[test]
    fn exchange_preserves_server_error_on_disconnect_and_recovers_only_after_ready() {
        let server_error = || Frame {
            start: 0,
            tag: b'E',
            body: b"C42601\0\0",
        };
        let mut disconnected = Exchange::new(Phase::ParseQuery, None);
        assert!(disconnected.accept(server_error()).unwrap().is_none());
        assert!(matches!(
            disconnected.read_error(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            Error::Postgres { sqlstate: Some(code) } if &code == b"42601"
        ));

        let mut recovered = Exchange::new(Phase::ParseQuery, None);
        assert!(recovered.accept(server_error()).unwrap().is_none());
        assert!(matches!(
            recovered.accept(Frame { start: 13, tag: b'Z', body: b"E" }),
            Ok(Some(CompletedExchange {
                status: PostgresTransactionStatus::FailedTransaction,
                result: Err(Error::Postgres { sqlstate: Some(code) }),
            })) if &code == b"42601"
        ));

        let mut incomplete = Exchange::new(Phase::ParseQuery, None);
        assert!(matches!(
            incomplete.accept(Frame {
                start: 0,
                tag: b'Z',
                body: b"I"
            }),
            Err(Error::Protocol("incomplete PostgreSQL response"))
        ));
    }
}
