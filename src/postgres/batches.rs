use std::num::NonZeroU32;
use std::ops::Range;

use tokio::io::{AsyncRead, AsyncWrite};

use super::asynchronous::{Database, ExchangeTransport, read_frame, write_message};
use super::encode::{self, Part};
use super::param::Parameters;
use super::pooled::ReceiveBuffers;
use super::receive::{Exchange, Phase, Reader, ResultMode};
use super::{PostgresFormat, ToSql};
use crate::{Error, Response, validate_sql};

/// Rows from a PostgreSQL query, fetched in bounded batches on one connection.
///
/// Later batches are requested by [`Self::next_batch`]. Rows and fields borrow
/// the receive buffer until their last use. Its capacity can grow to fit the
/// largest batch. Read through `None` or call [`Self::close`] to leave the
/// connection synchronized. Dropping an unfinished reader or cancelling
/// in-flight I/O closes the connection.
#[must_use = "read the batches or close the PostgreSQL portal"]
pub struct PostgresRowBatches<'connection, S> {
    database: &'connection mut Database<S>,
    buffer: BatchBuffer<'connection>,
    limit: i32,
    first_rows: Option<Range<usize>>,
}

impl<'connection, S: AsyncRead + AsyncWrite + Unpin> PostgresRowBatches<'connection, S> {
    pub(super) async fn start(
        database: &'connection mut Database<S>,
        buffer: BatchBuffer<'connection>,
        parameter_buffer: &mut Vec<u8>,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
        batch_size: NonZeroU32,
    ) -> Result<Self, Error> {
        let limit = i32::try_from(batch_size.get())
            .map_err(|_| Error::InvalidInput("PostgreSQL batch size exceeds i32::MAX"))?;
        validate_sql(sql)?;
        let params = Parameters::new(params, None, parameter_buffer)?;
        let request = encode::query_batch(sql, params.as_slice(), parameter_buffer, limit)?;

        database.discard_pending_portal();
        let mut batches = Self {
            database,
            buffer,
            limit,
            first_rows: None,
        };
        batches.require_connection()?;
        batches.buffer.prepare(&mut batches.database.unread)?;
        batches.first_rows = Some(batches.fetch(Phase::ParseQuery, request).await?);
        Ok(batches)
    }

    /// Borrow the next nonempty batch, or return `None` when the query ends.
    ///
    /// Parsed rows must be released before fetching again. An error returned by
    /// PostgreSQL is synchronized before it is reported to the caller.
    pub async fn next_batch(&mut self) -> Result<Option<Response<'_>>, Error> {
        self.require_connection()?;
        let rows = match self.first_rows.take() {
            Some(rows) => rows,
            None if self.database.portal_pending => {
                self.fetch(Phase::Execute, encode::execute_batch(self.limit))
                    .await?
            }
            None => return Ok(None),
        };
        Ok((!rows.is_empty())
            .then(|| Response::new(&self.buffer.active()[rows], PostgresFormat::Binary.into())))
    }

    /// Close the portal and synchronize without fetching the remaining rows.
    ///
    /// An explicit transaction remains open. For an implicit transaction,
    /// synchronization lets PostgreSQL finish it.
    pub async fn close(mut self) -> Result<(), Error> {
        self.require_connection()?;
        if self.database.portal_pending {
            self.database
                .exchange(
                    self.buffer.active(),
                    Phase::ClosePortal,
                    ResultMode::Rows(None),
                    encode::close_portal(),
                )
                .await?;
        }
        Ok(())
    }

    fn require_connection(&self) -> Result<(), Error> {
        if self.database.stream.is_none() {
            return Err(Error::Protocol("PostgreSQL connection is closed"));
        }
        Ok(())
    }

    async fn fetch<'message>(
        &mut self,
        phase: Phase,
        request: impl Iterator<Item = Part<'message>>,
    ) -> Result<Range<usize>, Error> {
        self.database
            .batch_exchange(self.buffer.active(), phase, request, self.limit)
            .await
    }
}

impl<S> Drop for PostgresRowBatches<'_, S> {
    fn drop(&mut self) {
        self.database.discard_pending_portal();
        if self.database.stream.is_none()
            && let BatchBuffer::Pooled(buffer) = &mut self.buffer
        {
            buffer.discard();
        }
    }
}

pub(super) enum BatchBuffer<'a> {
    Direct(&'a mut Vec<u8>),
    Pooled(&'a mut ReceiveBuffers),
}

impl BatchBuffer<'_> {
    fn prepare(&mut self, unread: &mut Range<usize>) -> Result<(), Error> {
        if let Self::Pooled(buffer) = self {
            buffer.prepare_batch_buffer(unread)?;
        }
        Ok(())
    }

    fn active(&mut self) -> &mut Vec<u8> {
        match self {
            Self::Direct(buffer) => buffer,
            Self::Pooled(buffer) => buffer.active_buffer(),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Database<S> {
    async fn batch_exchange<'message>(
        &mut self,
        buffer: &mut Vec<u8>,
        phase: Phase,
        request: impl Iterator<Item = Part<'message>>,
        limit: i32,
    ) -> Result<Range<usize>, Error> {
        let mut transport = ExchangeTransport {
            database: self,
            keep_connection: false,
        };
        let database = &mut *transport.database;
        database.portal_pending = true;
        let stream = database
            .stream
            .as_mut()
            .ok_or(Error::Protocol("PostgreSQL connection is closed"))?;
        write_message(stream, &mut database.write_buffer, request).await?;

        // Flush exposes each Execute result while keeping the portal active.
        // Sync is deferred until completion so the implicit transaction remains open.
        let mut reader = Reader::new(buffer, std::mem::take(&mut database.unread));
        let mut exchange = Exchange::new(phase, ResultMode::Rows(None));
        let mut rows = 0..0;
        let mut row_count = 0;
        let mut synced = false;
        loop {
            let frame = read_frame(stream, &mut reader)
                .await
                .map_err(|error| exchange.read_error(error))?;
            let tag = frame.tag;
            if exchange.is_portal_suspended(&frame) {
                if row_count != limit {
                    return Err(Error::Protocol("PostgreSQL suspended an incomplete batch"));
                }
                database.unread = reader.unread();
                transport.keep_connection = true;
                return Ok(rows);
            }
            if tag == b'Z' && !synced {
                return Err(Error::Protocol("PostgreSQL sent ReadyForQuery before Sync"));
            }
            if let Some(response) = exchange.accept(frame)? {
                transport.keep_connection = true;
                transport.database.finish_exchange(
                    response,
                    exchange.session_effects(),
                    reader.unread(),
                )?;
                return Ok(rows);
            }
            if tag == b'D' {
                if row_count == limit {
                    return Err(Error::Protocol("PostgreSQL exceeded the row batch limit"));
                }
                row_count += 1;
                rows.end = reader.unread().start;
            }
            if !synced && exchange.close_portal_after_execution() {
                write_message(stream, &mut database.write_buffer, encode::close_portal())
                    .await
                    .map_err(|error| exchange.read_error(error))?;
                synced = true;
            }
        }
    }
}
