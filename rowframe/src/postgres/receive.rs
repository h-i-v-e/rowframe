use std::ops::Range;

use super::PostgresError;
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

    #[inline]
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

    #[inline]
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

    pub(super) fn reclaim_consumed(&mut self) {
        // Discarding exchanges have no borrowed rows to keep. Only compact
        // when the next read would otherwise need to grow the buffer.
        if self.cursor != 0 && self.available == self.buffer.len() {
            let unread = self.unread();
            self.buffer.copy_within(unread, 0);
            self.available -= self.cursor;
            self.cursor = 0;
        }
    }

    pub(super) fn unread(&self) -> Range<usize> {
        self.cursor..self.available
    }
}

#[derive(Clone, Copy)]
pub(super) enum Phase {
    Close,
    #[cfg(feature = "postgres-async")]
    CloseQuery,
    #[cfg(feature = "postgres-async")]
    ClosePortal,
    ParsePrepare,
    ParseQuery,
    Bind,
    Execute,
    SimpleQuery {
        completed: bool,
    },
    SimpleRows {
        columns: usize,
    },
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

/// The row count reported when executing a SQL statement.
#[derive(Clone, Copy, Debug)]
pub struct ExecuteResult {
    rows_affected: u64,
    transaction_command: TransactionCommand,
}

impl ExecuteResult {
    /// Create a result from a row count reported by the backend.
    pub const fn from_rows_affected(rows_affected: u64) -> Self {
        Self {
            rows_affected,
            transaction_command: TransactionCommand::Other,
        }
    }

    /// Return the row count reported by the backend, or zero if the command has no row count.
    pub const fn rows_affected(&self) -> u64 {
        self.rows_affected
    }

    pub(super) fn command_is(&self, expected: TransactionCommand) -> bool {
        self.transaction_command == expected
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TransactionCommand {
    Begin,
    Commit,
    Rollback,
    Savepoint,
    Release,
    Other,
}

#[derive(Clone, Copy)]
pub(super) enum ResultMode {
    Rows(Option<usize>),
    #[cfg(feature = "postgres-async")]
    Pipeline(Option<usize>),
    Command,
    Discard,
}

impl ResultMode {
    fn expected_columns(self) -> Option<usize> {
        match self {
            Self::Rows(count) => count,
            #[cfg(feature = "postgres-async")]
            Self::Pipeline(count) => count,
            Self::Command | Self::Discard => None,
        }
    }

    fn keeps_rows(self) -> bool {
        !matches!(self, Self::Command | Self::Discard)
    }

    fn reads_command(self) -> bool {
        !matches!(self, Self::Rows(_) | Self::Discard)
    }
}

#[derive(Debug)]
pub(super) struct ExchangeOutput {
    pub(super) rows: Range<usize>,
    command: Option<ExecuteResult>,
    #[cfg(feature = "postgres-async")]
    invalidates_prepared: bool,
}

impl ExchangeOutput {
    pub(super) fn command(&self) -> Result<ExecuteResult, Error> {
        self.command
            .ok_or(Error::Protocol("missing PostgreSQL command completion"))
    }

    #[cfg(feature = "postgres-async")]
    pub(super) fn invalidates_prepared(&self) -> bool {
        self.invalidates_prepared
    }
}

#[cfg(feature = "postgres-async")]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum PreparedChange {
    #[default]
    None,
    Invalidate,
    DiscardAll,
}

#[cfg(feature = "postgres-async")]
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SessionEffects {
    pub(super) prepared: PreparedChange,
    pub(super) types: bool,
}

#[cfg(feature = "postgres-async")]
impl SessionEffects {
    fn from_command_tag(tag: &[u8]) -> Self {
        let types = super::type_cache::invalidates_type_cache(tag);
        let prepared = match tag {
            b"DEALLOCATE ALL" | b"DISCARD ALL" => PreparedChange::DiscardAll,
            b"DEALLOCATE" | b"DISCARD PLANS" | b"DISCARD TEMP" | b"ROLLBACK" | b"SET"
            | b"RESET" => PreparedChange::Invalidate,
            _ if types => PreparedChange::Invalidate,
            _ => PreparedChange::None,
        };
        Self { prepared, types }
    }

    fn record_command(&mut self, tag: &[u8]) {
        let next = Self::from_command_tag(tag);
        if self.prepared != PreparedChange::DiscardAll && next.prepared != PreparedChange::None {
            self.prepared = next.prepared;
        }
        self.types |= next.types;
    }
}

pub(super) struct CompletedExchange {
    pub(super) status: PostgresTransactionStatus,
    pub(super) result: Result<ExchangeOutput, Error>,
}

pub(super) struct Exchange {
    phase: Phase,
    mode: ResultMode,
    rows: Range<usize>,
    command: Option<ExecuteResult>,
    server_error: Option<Error>,
    result_error: Option<Error>,
    #[cfg(feature = "postgres-async")]
    session_effects: SessionEffects,
}

impl Exchange {
    pub(super) fn new(phase: Phase, mode: ResultMode) -> Self {
        Self {
            phase,
            mode,
            rows: 0..0,
            command: None,
            server_error: None,
            result_error: None,
            #[cfg(feature = "postgres-async")]
            session_effects: SessionEffects::default(),
        }
    }

    pub(super) fn accept(&mut self, frame: Frame<'_>) -> Result<Option<CompletedExchange>, Error> {
        self.accept_with_notifications(frame, |_| Ok(()))
    }

    #[cfg(feature = "postgres-async")]
    pub(super) fn session_effects(&self) -> SessionEffects {
        self.session_effects
    }

    #[cfg(feature = "postgres-async")]
    pub(super) fn is_portal_suspended(&self, frame: &Frame<'_>) -> bool {
        matches!(self.phase, Phase::Execute)
            && self.server_error.is_none()
            && frame.tag == b's'
            && frame.body.is_empty()
    }

    #[cfg(feature = "postgres-async")]
    pub(super) fn close_portal_after_execution(&mut self, suspended: bool) -> bool {
        if matches!(self.phase, Phase::Ready)
            || self.server_error.is_some()
            || (suspended && self.result_error.is_some())
        {
            // After ErrorResponse PostgreSQL skips Close and responds to Sync.
            self.phase = Phase::ClosePortal;
            true
        } else {
            false
        }
    }

    // Only a complete exchange can return a reusable query or server error.
    #[inline]
    pub(super) fn accept_with_notifications(
        &mut self,
        frame: Frame<'_>,
        on_notification: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<Option<CompletedExchange>, Error> {
        // DataRow is the only repeated frame of an extended query. It never
        // advances the phase, even when we must drain a column count error.
        if frame.tag == b'D' && matches!(self.phase, Phase::Execute) && self.server_error.is_none()
        {
            let count = data_row_column_count(frame.body)?;
            if let Some(expected) = self.mode.expected_columns()
                && expected != count
            {
                self.result_error.get_or_insert(Error::ColumnCount {
                    expected,
                    actual: count,
                });
            }
            return Ok(None);
        }
        self.accept_control(frame, on_notification)
    }

    fn accept_control(
        &mut self,
        frame: Frame<'_>,
        on_notification: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<Option<CompletedExchange>, Error> {
        match frame.tag {
            // PostgreSQL may send these asynchronously alongside any response.
            b'N' | b'A' | b'S' => {
                if frame.tag == b'A' {
                    on_notification(frame.body)?;
                } else if frame.tag == b'S' {
                    read_parameter_status(frame.body)?;
                }
                // Exclude leading metadata so an empty result has an empty range.
                // Once a DataRow arrives, the start stays fixed.
                if matches!(self.phase, Phase::Execute)
                    && self.mode.keeps_rows()
                    && self.rows.start == frame.start
                {
                    self.rows.start += HEADER_LEN + frame.body.len();
                }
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
                } else if matches!(
                    self.phase,
                    Phase::Ready | Phase::SimpleQuery { completed: true }
                ) {
                    self.result_error.take().map_or_else(
                        || {
                            Ok(ExchangeOutput {
                                rows: self.rows.clone(),
                                command: self.command,
                                #[cfg(feature = "postgres-async")]
                                invalidates_prepared: self.session_effects.prepared
                                    != PreparedChange::None,
                            })
                        },
                        Err,
                    )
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
            #[cfg(feature = "postgres-async")]
            (Phase::CloseQuery, b'3', []) => Phase::ParseQuery,
            #[cfg(feature = "postgres-async")]
            (Phase::ClosePortal, b'3', []) => Phase::Ready,
            (Phase::ParsePrepare, b'1', []) => Phase::Ready,
            (Phase::ParseQuery, b'1', []) => Phase::Bind,
            (Phase::Bind, b'2', []) => {
                // Keep ParseComplete, BindComplete and CommandComplete out of
                // every subsequent pass over the borrowed response.
                if self.mode.keeps_rows() {
                    self.rows.start = frame.start + HEADER_LEN;
                }
                Phase::Execute
            }
            (
                phase @ (Phase::Execute | Phase::SimpleQuery { .. } | Phase::SimpleRows { .. }),
                b'C',
                body,
            ) => {
                let Some((tag, [])) = c_string(body) else {
                    return Err(Error::Protocol("invalid PostgreSQL CommandComplete"));
                };
                if self.mode.reads_command() {
                    self.command = Some(read_command_tag(tag)?);
                }
                #[cfg(feature = "postgres-async")]
                {
                    self.session_effects.record_command(tag);
                }
                if matches!(phase, Phase::Execute) {
                    if self.mode.keeps_rows() {
                        self.rows.end = frame.start;
                    }
                    Phase::Ready
                } else {
                    Phase::SimpleQuery { completed: true }
                }
            }
            (Phase::SimpleQuery { .. }, b'T', [high, low, ..]) => Phase::SimpleRows {
                columns: usize::from(u16::from_be_bytes([*high, *low])),
            },
            (Phase::SimpleRows { columns }, b'D', body) => {
                if data_row_column_count(body)? != columns {
                    return Err(Error::Protocol(
                        "invalid PostgreSQL simple query column count",
                    ));
                }
                Phase::SimpleRows { columns }
            }
            (Phase::SimpleQuery { completed: false }, b'I', []) => {
                Phase::SimpleQuery { completed: true }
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

fn read_command_tag(tag: &[u8]) -> Result<ExecuteResult, Error> {
    if tag.is_empty() {
        return Err(Error::Protocol("empty PostgreSQL command tag"));
    }

    let mut parts = tag.split(|&byte| byte == b' ');
    let rows_affected = match parts.next() {
        Some(b"INSERT") => {
            let oid = read_command_count(parts.next())?;
            if u32::try_from(oid).is_err() {
                return Err(Error::Protocol("invalid PostgreSQL INSERT command OID"));
            }
            read_command_count(parts.next())?
        }
        Some(b"COPY" | b"DELETE" | b"FETCH" | b"MERGE" | b"MOVE" | b"SELECT" | b"UPDATE") => {
            read_command_count(parts.next())?
        }
        _ => {
            return Ok(ExecuteResult {
                rows_affected: 0,
                transaction_command: match tag {
                    b"BEGIN" => TransactionCommand::Begin,
                    b"COMMIT" => TransactionCommand::Commit,
                    b"ROLLBACK" => TransactionCommand::Rollback,
                    b"SAVEPOINT" => TransactionCommand::Savepoint,
                    b"RELEASE" => TransactionCommand::Release,
                    _ => TransactionCommand::Other,
                },
            });
        }
    };
    if parts.next().is_some() {
        return Err(Error::Protocol("invalid PostgreSQL command row count"));
    }
    Ok(ExecuteResult::from_rows_affected(rows_affected))
}

fn read_command_count(bytes: Option<&[u8]>) -> Result<u64, Error> {
    bytes
        .filter(|bytes| !bytes.is_empty() && bytes.iter().all(u8::is_ascii_digit))
        .and_then(|bytes| std::str::from_utf8(bytes).ok()?.parse().ok())
        .ok_or(Error::Protocol("invalid PostgreSQL command row count"))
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
    let mut constraint = None;
    while let Some((&field, rest)) = body.split_first() {
        if field == 0 {
            return if rest.is_empty() {
                Ok(PostgresError::Server {
                    sqlstate,
                    constraint: constraint.map(Box::from),
                }
                .into())
            } else {
                Err(Error::Protocol("trailing PostgreSQL ErrorResponse bytes"))
            };
        }
        let (value, rest) =
            c_string(rest).ok_or(Error::Protocol("invalid PostgreSQL ErrorResponse"))?;
        match field {
            b'C' => {
                sqlstate = value.try_into().ok().filter(|code: &[u8; 5]| {
                    code.iter()
                        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
                });
                if sqlstate.is_none() {
                    return Err(Error::Protocol("invalid PostgreSQL SQLSTATE"));
                }
            }
            b'n' => {
                let name = std::str::from_utf8(value)
                    .map_err(|_| Error::Protocol("invalid PostgreSQL constraint name encoding"))?;
                constraint = Some(name);
            }
            _ => {}
        }
        body = rest;
    }
    Err(Error::Protocol("unterminated PostgreSQL ErrorResponse"))
}

#[cfg(test)]
mod robustness;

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
        let mut disconnected = Exchange::new(Phase::ParseQuery, ResultMode::Rows(None));
        assert!(disconnected.accept(server_error()).unwrap().is_none());
        assert!(matches!(
            disconnected.read_error(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            Error::Postgres(PostgresError::Server { sqlstate: Some(code), .. }) if &code == b"42601"
        ));

        let mut recovered = Exchange::new(Phase::ParseQuery, ResultMode::Rows(None));
        assert!(recovered.accept(server_error()).unwrap().is_none());
        assert!(matches!(
            recovered.accept(Frame { start: 13, tag: b'Z', body: b"E" }),
            Ok(Some(CompletedExchange {
                status: PostgresTransactionStatus::FailedTransaction,
                result: Err(Error::Postgres(PostgresError::Server { sqlstate: Some(code), .. })),
            })) if &code == b"42601"
        ));

        let mut incomplete = Exchange::new(Phase::ParseQuery, ResultMode::Rows(None));
        assert!(matches!(
            incomplete.accept(Frame {
                start: 0,
                tag: b'Z',
                body: b"I"
            }),
            Err(Error::Protocol("incomplete PostgreSQL response"))
        ));
    }

    #[test]
    fn parses_postgres_command_counts() {
        for (tag, expected) in [
            (&b"INSERT 0 42"[..], 42),
            (b"INSERT 123 3", 3),
            (b"UPDATE 0", 0),
            (b"DELETE 18446744073709551615", u64::MAX),
            (b"MERGE 5", 5),
            (b"SELECT 8", 8),
            (b"COPY 9", 9),
            (b"MOVE 4", 4),
            (b"FETCH 7", 7),
            (b"CREATE TABLE", 0),
        ] {
            assert_eq!(read_command_tag(tag).unwrap().rows_affected(), expected);
        }

        for tag in [
            &b""[..],
            b"INSERT 2",
            b"INSERT 4294967296 1",
            b"INSERT OID 1",
            b"UPDATE",
            b"UPDATE  1",
            b"UPDATE +1",
            b"UPDATE -1",
            b"UPDATE 1 2",
            b"DELETE 18446744073709551616",
        ] {
            assert!(matches!(read_command_tag(tag), Err(Error::Protocol(_))));
        }
    }

    #[test]
    fn response_range_excludes_control_frames_and_preserves_interleaved_notices() {
        let rows = b"D\0\0\0\x06\0\0N\0\0\0\x05\0D\0\0\0\x06\0\0";
        let mut buffer = [
            &b"1\0\0\0\x042\0\0\0\x04"[..],
            b"N\0\0\0\x05\0A\0\0\0\x0c\0\0\0\x01a\0b\0",
            b"S\0\0\0\x19client_encoding\0UTF8\0",
            rows,
            b"C\0\0\0\x0dSELECT 2\0Z\0\0\0\x05I",
            b"N\0\0",
        ]
        .concat();
        let length = buffer.len();
        let mut reader = Reader::new(&mut buffer, 0..length);
        let mut exchange = Exchange::new(Phase::ParseQuery, ResultMode::Rows(Some(0)));
        let mut notifications = 0;
        let output = loop {
            let end = reader.frame_end().unwrap().unwrap();
            let result = exchange.accept_with_notifications(reader.take_frame(end), |body| {
                assert_eq!(body, b"\0\0\0\x01a\0b\0");
                notifications += 1;
                Ok(())
            });
            if let Some(done) = result.unwrap() {
                break done.result.unwrap();
            }
        };
        assert_eq!(notifications, 1);
        assert_eq!(reader.unread(), length - 3..length);
        assert_eq!(&buffer[output.rows], rows);
    }

    #[test]
    fn leading_parameter_status_still_checks_the_client_encoding() {
        let mut exchange = Exchange::new(Phase::Execute, ResultMode::Rows(None));
        let status = Frame {
            start: 0,
            tag: b'S',
            body: b"client_encoding\0LATIN1\0",
        };
        assert!(matches!(
            exchange.accept(status),
            Err(Error::Unsupported(_))
        ));
    }

    #[test]
    fn data_row_fast_path_preserves_protocol_errors() {
        let row = |body| Frame {
            start: 0,
            tag: b'D',
            body,
        };
        let mut exchange = Exchange::new(Phase::Execute, ResultMode::Rows(Some(1)));
        assert!(matches!(
            exchange.accept(row(b"\0\x01")),
            Err(Error::Protocol(_))
        ));
        exchange
            .accept(Frame {
                start: 0,
                tag: b'E',
                body: b"C42601\0\0",
            })
            .unwrap();
        assert!(matches!(
            exchange.accept(row(b"\0\0")),
            Err(Error::Protocol("unexpected frame after PostgreSQL error"))
        ));
    }

    #[test]
    fn exchange_uses_command_metadata_only_for_execute() {
        let complete = || Frame {
            start: 0,
            tag: b'C',
            body: b"INSERT 0 42\0",
        };
        let ready = || Frame {
            start: 17,
            tag: b'Z',
            body: b"I",
        };
        let mut query = Exchange::new(Phase::Execute, ResultMode::Rows(None));
        assert!(query.accept(complete()).unwrap().is_none());
        let output = query.accept(ready()).unwrap().unwrap().result.unwrap();
        assert_eq!(output.rows, 0..0);
        assert!(output.command.is_none());

        let mut command = Exchange::new(Phase::Execute, ResultMode::Command);
        assert!(command.accept(complete()).unwrap().is_none());
        let output = command.accept(ready()).unwrap().unwrap().result.unwrap();
        assert_eq!(output.command().unwrap().rows_affected(), 42);
    }

    #[test]
    fn exposes_constraint_and_sqlstate_from_postgres_error() {
        let response = b"SERROR\0C23505\0Mduplicate key\0nfilm_title_key\0\0";
        let Error::Postgres(error) = read_server_error(response).unwrap() else {
            panic!("expected PostgreSQL error");
        };
        assert_eq!(error.sqlstate(), Some("23505"));
        assert_eq!(error.constraint(), Some("film_title_key"));
    }
}
