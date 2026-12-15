use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::ops::Range;

use tokio::io::{AsyncRead, AsyncWrite};

use super::asynchronous::{Database, ExchangeTransport, read_frame, write_message};
use super::encode::{self, Part};
use super::param::Parameters;
use super::pooled::ReceiveBuffers;
use super::receive::{Exchange, Phase, Reader, ResultMode};
use super::{PostgresFormats, ToSql};
use crate::{Error, FromRow, Response, TypedResponse, validate_sql};

/// Rows from a PostgreSQL query, fetched in bounded batches on one connection.
///
/// Later batches are requested by [`Self::next_batch`]. Rows and fields borrow
/// the receive buffer until their last use. Its capacity can grow to fit the
/// largest batch. Read through `None` or call [`Self::close`] to leave the
/// connection synchronized. Dropping the reader while its portal is suspended
/// or cancelling in-flight I/O closes the connection.
///
/// # Example
///
/// The limit counts rows, so a batch containing large values can still use
/// substantial memory. Use a positive size no greater than `i32::MAX`.
///
/// ```no_run
/// use std::num::NonZeroU32;
/// use rowframe::{Error, postgres::PooledPostgresConnection};
///
/// # async fn scan(db: &mut PooledPostgresConnection<tokio::net::TcpStream>) -> Result<(), Error> {
/// let limit = NonZeroU32::new(256).unwrap();
/// let mut reader = db.query_batches("SELECT id FROM account ORDER BY id", &[], limit).await?;
/// while let Some(batch) = reader.next_batch().await? {
///     for row in batch.rows() {
///         let id: i64 = row.fields().decode_next()?;
///         println!("{id}");
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[must_use = "read the batches or close the PostgreSQL portal"]
pub struct PostgresRowBatches<'connection, S> {
    database: &'connection mut Database<S>,
    buffer: BatchBuffer<'connection>,
    limit: i32,
    formats: PostgresFormats<'static>,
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
        formats: PostgresFormats<'static>,
    ) -> Result<Self, Error> {
        let limit = i32::try_from(batch_size.get())
            .map_err(|_| Error::InvalidInput("PostgreSQL batch size exceeds i32::MAX"))?;
        validate_sql(sql)?;
        let params = Parameters::new(params, None, parameter_buffer)?;
        let mut request =
            encode::query_batch(sql, params.as_slice(), parameter_buffer, formats, limit)?;

        database.discard_pending_portal();
        let mut batches = Self {
            database,
            buffer,
            limit,
            formats,
            first_rows: None,
        };
        batches.require_connection()?;
        batches.buffer.prepare(&mut batches.database.unread)?;
        batches.first_rows = Some(batches.fetch(Phase::ParseQuery, &mut request).await?);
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
                self.fetch(Phase::Execute, &mut encode::execute_batch(self.limit))
                    .await?
            }
            None => return Ok(None),
        };
        Ok((!rows.is_empty()).then(|| Response::new(&self.buffer.active()[rows], self.formats)))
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
        request: &mut impl Iterator<Item = Part<'message>>,
    ) -> Result<Range<usize>, Error> {
        self.database
            .batch_exchange(
                self.buffer.active(),
                phase,
                request,
                self.limit,
                self.formats.expected_count(),
            )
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

/// PostgreSQL row batches with a decoder that can borrow the current batch.
///
/// Iterate each response to decode its rows. Read through `None` or call
/// [`Self::close`] to leave the connection synchronized. Dropping the reader
/// while its portal is suspended or cancelling in-flight I/O closes the connection.
#[must_use = "read the batches or close the PostgreSQL portal"]
pub struct TypedPostgresRowBatches<'connection, S, T> {
    raw: PostgresRowBatches<'connection, S>,
    projection: PhantomData<fn() -> T>,
}

impl<'connection, S: AsyncRead + AsyncWrite + Unpin, T: FromRow>
    TypedPostgresRowBatches<'connection, S, T>
{
    /// Wrap a batch reader for lazy typed decoding.
    pub const fn new(raw: PostgresRowBatches<'connection, S>) -> Self {
        Self {
            raw,
            projection: PhantomData,
        }
    }

    /// Borrow the next nonempty batch, or return `None` when the query ends.
    pub async fn next_batch(&mut self) -> Result<Option<TypedResponse<Response<'_>, T>>, Error> {
        Ok(self.raw.next_batch().await?.map(TypedResponse::new))
    }

    /// Close the portal and synchronize without fetching the remaining rows.
    /// An explicit transaction remains open.
    pub async fn close(self) -> Result<(), Error> {
        self.raw.close().await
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
        request: &mut impl Iterator<Item = Part<'message>>,
        limit: i32,
        column_count: Option<usize>,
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
        let mut exchange = Exchange::new(phase, ResultMode::Rows(column_count));
        let mut rows = 0..0;
        let mut row_count = 0;
        let mut synced = false;
        loop {
            let frame = read_frame(stream, &mut reader)
                .await
                .map_err(|error| exchange.read_error(error))?;
            let tag = frame.tag;
            let suspended = exchange.is_portal_suspended(&frame);
            if suspended && row_count != limit {
                return Err(Error::Protocol("PostgreSQL suspended an incomplete batch"));
            }
            if tag == b'Z' && !synced {
                return Err(Error::Protocol("PostgreSQL sent ReadyForQuery before Sync"));
            }
            if !suspended && let Some(response) = exchange.accept(frame)? {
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
            if !synced && exchange.close_portal_after_execution(suspended) {
                write_message(stream, &mut database.write_buffer, encode::close_portal())
                    .await
                    .map_err(|error| exchange.read_error(error))?;
                synced = true;
            } else if suspended {
                database.unread = reader.unread();
                transport.keep_connection = true;
                return Ok(rows);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    use super::*;
    use crate::postgres::{
        BufferPool, PooledPostgresConnection, PostgresFormat, PostgresTransactionStatus,
    };

    const PARSED_AND_BOUND: &[u8] = b"1\0\0\0\x042\0\0\0\x04";
    const SUSPENDED: &[u8] = b"s\0\0\0\x04";
    const CLOSED_AND_READY: &[u8] = b"3\0\0\0\x04Z\0\0\0\x05I";

    async fn expect_request(server: &mut DuplexStream, tags: &[u8]) {
        for &tag in tags {
            assert_eq!(server.read_u8().await.unwrap(), tag);
            let length = server.read_u32().await.unwrap() as usize - 4;
            server.read_exact(&mut [0; 128][..length]).await.unwrap();
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    #[cfg(feature = "postgres-postgis")]
    #[test]
    fn typed_batches_keep_mixed_formats_and_release_query_inputs_after_start() {
        use crate::Row;
        use crate::postgres::postgis::GeometryRef;

        const POINT: &str = "0101000000000000000000F03F0000000000000040";
        const FORMATS: PostgresFormats<'static> =
            PostgresFormats::PerColumn(&[PostgresFormat::Text, PostgresFormat::Binary]);

        struct Place;

        impl FromRow for Place {
            type Output<'row> = (GeometryRef<'row>, i32);

            fn from_row(row: Row<'_>) -> Result<Self::Output<'_>, Error> {
                row.require_field_count(2)?;
                let mut fields = row.fields();
                Ok((fields.decode_next()?, fields.decode_next()?))
            }
        }

        runtime().block_on(async {
            let (client, mut server) = duplex(1024);
            let mut database = Database::new(client, 0..0, PostgresTransactionStatus::Idle);
            let server = tokio::spawn(async move {
                expect_request(&mut server, b"P").await;
                let mut bind = [0; 22];
                assert_eq!(server.read_u8().await.unwrap(), b'B');
                assert_eq!(server.read_u32().await.unwrap(), 26);
                server.read_exact(&mut bind).await.unwrap();
                assert_eq!(
                    &bind,
                    b"\0\0\0\x01\0\x01\0\x01\0\0\0\x04name\0\x02\0\0\0\x01"
                );
                expect_request(&mut server, b"EH").await;
                server.write_all(PARSED_AND_BOUND).await.unwrap();

                for number in [7_i32, 8] {
                    if number == 8 {
                        expect_request(&mut server, b"EH").await;
                    }
                    server
                        .write_all(b"D\0\0\0\x3c\0\x02\0\0\0\x2a")
                        .await
                        .unwrap();
                    server.write_all(POINT.as_bytes()).await.unwrap();
                    server.write_u32(4).await.unwrap();
                    server.write_i32(number).await.unwrap();
                    server.write_all(SUSPENDED).await.unwrap();
                }
                expect_request(&mut server, b"CS").await;
                server.write_all(CLOSED_AND_READY).await.unwrap();
            });

            let mut buffer = Vec::new();
            let raw = {
                let sql = String::from(
                    "SELECT ST_Point(1, 2), n FROM generate_series(7, 9) AS n WHERE $1 = 'name'",
                );
                let name = String::from("name");
                let mut params = Vec::new();
                PostgresRowBatches::start(
                    &mut database,
                    BatchBuffer::Direct(&mut buffer),
                    &mut params,
                    &sql,
                    &[&name],
                    NonZeroU32::MIN,
                    FORMATS,
                )
                .await
                .unwrap()
            };
            let mut batches = TypedPostgresRowBatches::<_, Place>::new(raw);
            for expected in [7, 8] {
                let batch = batches.next_batch().await.unwrap().unwrap();
                let (point, number) = batch.rows().next().unwrap().unwrap();
                assert_eq!(point.as_hex_ewkb(), Some(POINT));
                assert_eq!(number, expected);
            }
            batches.close().await.unwrap();
            assert_eq!(database.status(), Some(PostgresTransactionStatus::Idle));
            server.await.unwrap();
        });
    }

    #[test]
    fn a_column_count_mismatch_closes_a_suspended_portal_and_synchronizes() {
        runtime().block_on(async {
            let (client, mut server) = duplex(256);
            let buffers = BufferPool::new(1, 64).for_connection();
            let lease = buffers.allocate().unwrap();
            let database = Database::new(client, 0..0, PostgresTransactionStatus::Idle);
            let mut connection = PooledPostgresConnection::from_connected(database, buffers, lease);
            let server = tokio::spawn(async move {
                expect_request(&mut server, b"PBEH").await;
                server.write_all(PARSED_AND_BOUND).await.unwrap();
                server
                    .write_all(b"D\0\0\0\x10\0\x02\0\0\0\x011\0\0\0\x012")
                    .await
                    .unwrap();
                server.write_all(SUSPENDED).await.unwrap();
                expect_request(&mut server, b"CS").await;
                server.write_all(CLOSED_AND_READY).await.unwrap();
            });

            let result = connection
                .query_batches_with_formats(
                    "SELECT 1, 2",
                    &[],
                    PostgresFormats::PerColumn(&[PostgresFormat::Text]),
                    NonZeroU32::MIN,
                )
                .await;
            assert!(matches!(
                result,
                Err(Error::ColumnCount {
                    expected: 1,
                    actual: 2
                })
            ));
            drop(result);
            assert_eq!(
                connection.transaction_status(),
                Some(PostgresTransactionStatus::Idle)
            );
            server.await.unwrap();
        });
    }
}
