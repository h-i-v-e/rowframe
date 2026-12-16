//! Extended queries with one Sync per statement and full-duplex I/O.

use std::{
    future::poll_fn,
    io,
    iter::FusedIterator,
    pin::Pin,
    task::{Context, Poll, ready},
    vec::Drain,
};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::{
    ExecuteResult, ParamType, PostgresFormat, PostgresFormats, ToSql,
    asynchronous::{Database, ExchangeTransport, read_frame},
    encode,
    param::Parameters,
    query_message,
    receive::{Exchange, ExchangeOutput, Phase, Reader, ResultMode},
};
use crate::{Error, Response, RowSource, Rows};

/// A reusable queue of independent PostgreSQL statements.
///
/// Each call to [`query`](Self::query) encodes its arguments immediately. Run the
/// queue with [`AsyncPostgresConnection::pipeline`](super::AsyncPostgresConnection::pipeline)
/// or [`PooledPostgresConnection::pipeline`](super::PooledPostgresConnection::pipeline).
/// PostgreSQL executes the statements in order. The client can send later
/// statements before earlier responses arrive. Each statement uses an unnamed
/// Parse/Bind/Execute and its own Sync. Outside an explicit transaction, later
/// statements can therefore succeed even after a previous one failed.
///
/// To bind many sets of parameters to one prepared statement, pass an empty
/// queue to [`AsyncPostgresStatement::pipeline`](super::AsyncPostgresStatement::pipeline)
/// or [`PooledPostgresStatement::pipeline`](super::PooledPostgresStatement::pipeline).
///
/// The whole group is buffered. Limit group size to bound memory and the time
/// until results become available. The queue retains its capacity for reuse.
/// Never assume a failed or cancelled exchange left the database unchanged.
///
/// ```no_run
/// use rowframe::{Error, postgres::{PooledPostgresConnection, PostgresPipeline}};
///
/// # async fn run(db: &mut PooledPostgresConnection<tokio::net::TcpStream>) -> Result<(), Error> {
/// let mut requests = PostgresPipeline::new();
/// for id in [1_i64, 3, 5] {
///     requests.query("SELECT name FROM account WHERE id = $1", &[&id])?;
/// }
/// for result in db.pipeline(&mut requests).await? {
///     for row in result?.rows() {
///         let name: &str = row.fields().decode_next()?;
///         println!("{name}");
///     }
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
pub struct PostgresPipeline {
    bytes: Vec<u8>,
    parameters: Vec<u8>,
    count: usize,
    results: Vec<Result<ExchangeOutput, Error>>,
}

impl PostgresPipeline {
    /// Start with an empty queue. No allocation is required until the first query.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of queued statements.
    pub fn len(&self) -> usize {
        self.count
    }

    /// Whether the queue contains no statements.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Drop all queued statements without sending them. Keep the allocated storage.
    pub fn clear(&mut self) {
        self.count = 0;
        self.bytes.clear();
        self.results.clear();
        self.parameters.clear();
    }

    /// Append one statement with binary results, including commands without rows.
    ///
    /// Invalid SQL text or parameter encoding leaves earlier entries intact.
    /// The server performs SQL parsing and execution only when the queue runs.
    pub fn query(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<(), Error> {
        if self.is_empty() {
            // Also forget any bytes left behind by a cancelled submission.
            self.clear();
        }
        let params = Parameters::new(params, None, &mut self.parameters)?;
        let parts = query_message(
            sql,
            params.as_slice(),
            &self.parameters,
            PostgresFormat::Binary.into(),
        )?;
        append(&mut self.bytes, parts)?;
        self.count += 1;
        Ok(())
    }

    pub(super) async fn run<'a, S: AsyncRead + AsyncWrite + Unpin>(
        &'a mut self,
        db: &'a mut Database<S>,
        buffer: &'a mut Vec<u8>,
    ) -> Result<PipelineResults<'a>, Error> {
        let count = std::mem::take(&mut self.count);
        self.submit(
            db,
            buffer,
            count,
            Phase::ParseQuery,
            PostgresFormat::Binary.into(),
        )
        .await
    }

    pub(super) fn bind_many<'p, P: ToSql + ?Sized + 'p, const N: usize>(
        &mut self,
        params: impl IntoIterator<Item = [&'p P; N]>,
        types: Option<&[ParamType]>,
        formats: PostgresFormats<'_>,
    ) -> Result<usize, Error> {
        if !self.is_empty() {
            return Err(Error::InvalidInput(
                "prepared pipeline requires an empty queue",
            ));
        }
        // Never mark prepared bytes as queued SQL, even when an iterator or
        // encoder fails. They belong exclusively to the current statement.
        self.clear();
        let mut count = 0;
        for values in params {
            let encoded = Parameters::new(&values, types, &mut self.parameters)?;
            let parts = encode::execute(encoded.as_slice(), &self.parameters, formats)?;
            append(&mut self.bytes, parts)?;
            count += 1;
        }
        Ok(count)
    }

    pub(super) async fn submit<'a, S: AsyncRead + AsyncWrite + Unpin>(
        &'a mut self,
        db: &'a mut Database<S>,
        buffer: &'a mut Vec<u8>,
        count: usize,
        phase: Phase,
        formats: PostgresFormats<'a>,
    ) -> Result<PipelineResults<'a>, Error> {
        db.discard_pending_portal();
        if db.stream.is_none() {
            return Err(Error::Protocol("PostgreSQL connection is closed"));
        }
        self.results.clear();
        self.results.try_reserve(count)?;
        if count != 0 {
            let mut guard = ExchangeTransport {
                database: db,
                keep_connection: false,
            };
            let mut reader = Reader::new(buffer, std::mem::take(&mut guard.database.unread));
            let mut outgoing = Outgoing {
                bytes: &self.bytes,
                flushed: false,
            };
            for _ in 0..count {
                let mut exchange =
                    Exchange::new(phase, ResultMode::Pipeline(formats.expected_count()));
                let mut io = Duplex {
                    stream: guard
                        .database
                        .stream
                        .as_mut()
                        .expect("open during exchange"),
                    outgoing: &mut outgoing,
                };
                let response = read_response(&mut io, &mut reader, &mut exchange).await?;
                self.results.push(guard.database.finish_exchange(
                    response,
                    exchange.session_effects(),
                    reader.unread(),
                ));
            }
            let stream = guard
                .database
                .stream
                .as_mut()
                .expect("open during exchange");
            poll_fn(|cx| outgoing.send(cx, stream)).await?;
            guard.keep_connection = true;
        }
        self.bytes.clear();
        Ok(PipelineResults {
            buffer,
            formats,
            results: self.results.drain(..),
        })
    }
}

fn append<'a>(
    output: &mut Vec<u8>,
    parts: impl Iterator<Item = encode::Part<'a>>,
) -> Result<(), Error> {
    let start = output.len();
    for part in parts {
        let bytes = part.bytes();
        if let Err(error) = output.try_reserve(bytes.len()) {
            output.truncate(start);
            return Err(error.into());
        }
        output.extend_from_slice(bytes);
    }
    Ok(())
}

async fn read_response(
    stream: &mut (impl AsyncRead + Unpin),
    reader: &mut Reader<'_>,
    exchange: &mut Exchange,
) -> Result<super::receive::CompletedExchange, Error> {
    loop {
        let frame = read_frame(stream, reader)
            .await
            .map_err(|e| exchange.read_error(e))?;
        if let Some(response) = exchange.accept(frame)? {
            return Ok(response);
        }
    }
}

/// Ordered outcomes of a fully drained pipeline. Dropping the iterator early
/// releases the remaining outcomes. It does not cancel any statement.
#[must_use = "each pipeline entry can report a separate SQL error"]
pub struct PipelineResults<'a> {
    buffer: &'a [u8],
    formats: PostgresFormats<'a>,
    results: Drain<'a, Result<ExchangeOutput, Error>>,
}

impl<'a> Iterator for PipelineResults<'a> {
    type Item = Result<PipelineResponse<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let output = self.results.next()?;
        Some(output.and_then(|out| {
            let command = out.command()?;
            let rows = Response::new(&self.buffer[out.rows], self.formats);
            Ok(PipelineResponse { rows, command })
        }))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.results.size_hint()
    }
}

impl ExactSizeIterator for PipelineResults<'_> {}
impl FusedIterator for PipelineResults<'_> {}

/// One successful statement in a pipeline, borrowing the shared receive buffer.
#[derive(Debug)]
pub struct PipelineResponse<'a> {
    rows: Response<'a>,
    command: ExecuteResult,
}

impl<'a> PipelineResponse<'a> {
    /// Iterate the result without allocating an index or copying rows.
    pub fn rows(&self) -> Rows<'a> {
        self.rows.rows()
    }

    /// Return the affected row count reported by PostgreSQL, or zero for
    /// commands that do not report a count.
    pub fn rows_affected(&self) -> u64 {
        self.command.rows_affected()
    }
}

impl RowSource for PipelineResponse<'_> {
    fn rows(&self) -> Rows<'_> {
        self.rows()
    }
}

// A large result can fill the server's send buffer before the client has
// finished sending the group. Keep reading when the write side blocks.
struct Outgoing<'a> {
    bytes: &'a [u8],
    flushed: bool,
}

impl Outgoing<'_> {
    fn send(
        &mut self,
        cx: &mut Context<'_>,
        stream: &mut (impl AsyncWrite + Unpin),
    ) -> Poll<io::Result<()>> {
        while !self.bytes.is_empty() {
            match ready!(Pin::new(&mut *stream).poll_write(cx, self.bytes)) {
                Ok(0) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Ok(n) => self.bytes = &self.bytes[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
        if !self.flushed {
            ready!(Pin::new(stream).poll_flush(cx))?;
            self.flushed = true;
        }
        Poll::Ready(Ok(()))
    }
}

struct Duplex<'a, 'b, S> {
    stream: &'a mut S,
    outgoing: &'a mut Outgoing<'b>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for Duplex<'_, '_, S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Poll::Ready(Err(error)) = this.outgoing.send(cx, this.stream) {
            return Poll::Ready(Err(error));
        }
        Pin::new(&mut *this.stream).poll_read(cx, buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::PostgresTransactionStatus::Idle;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    const RESPONSE: &[u8] = b"1\0\0\0\x042\0\0\0\x04D\0\0\0\x0e\0\x01\0\0\0\x04\0\0\0\x2aC\0\0\0\x0dSELECT 1\0Z\0\0\0\x05I";

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn invalid_input_preserves_the_queue_and_clear_reuses_it() {
        let mut queue = PostgresPipeline::new();
        queue.query("SELECT $1", &[&1_i32]).unwrap();
        let len = queue.bytes.len();
        for sql in [" ", "SELECT \0"] {
            assert!(queue.query(sql, &[]).is_err());
            assert_eq!(queue.len(), 1);
            assert_eq!(queue.bytes.len(), len);
        }
        queue.clear();
        assert!(queue.is_empty());
        assert!(queue.bytes.is_empty());
        assert!(queue.bytes.capacity() >= len);
    }

    #[test]
    fn sends_both_requests_before_first_reply_and_reads_under_backpressure() {
        runtime().block_on(async {
            // In the first case the server waits for both Syncs. In the second
            // the two peers would deadlock if the client finished writing first.
            for reply_early in [false, true] {
                let (client, mut server) = duplex(8);
                let mut db = Database::new(client, 0..0, Idle);
                let mut queue = PostgresPipeline::new();
                let mut buffer = Vec::new();
                assert_eq!(queue.run(&mut db, &mut buffer).await.unwrap().len(), 0);
                for _ in 0..2 {
                    queue.query("SELECT $1", &[&42_i32]).unwrap();
                }
                let peer = tokio::spawn(async move {
                    for i in 0..2 {
                        for tag in b"PBES" {
                            assert_eq!(server.read_u8().await.unwrap(), *tag);
                            let n = server.read_u32().await.unwrap() - 4;
                            let mut body = vec![0; n as usize];
                            server.read_exact(&mut body).await.unwrap();
                        }
                        if reply_early || i == 1 {
                            server.write_all(RESPONSE).await.unwrap();
                        }
                    }
                    if !reply_early {
                        server.write_all(RESPONSE).await.unwrap();
                    }
                });
                let responses =
                    tokio::time::timeout(Duration::from_secs(3), queue.run(&mut db, &mut buffer))
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(responses.len(), 2);
                for response in responses {
                    let response = response.unwrap();
                    assert_eq!(response.rows_affected(), 1);
                    let n: i32 = response
                        .rows()
                        .next()
                        .unwrap()
                        .fields()
                        .decode_next()
                        .unwrap();
                    assert_eq!(n, 42);
                }
                peer.await.unwrap();
                assert_eq!(db.status(), Some(Idle));
                assert!(queue.is_empty());
            }
        });
    }

    #[test]
    fn cancellation_or_invalid_frame_discards_transport_and_consumes_requests() {
        runtime().block_on(async {
            for malformed in [false, true] {
                let (client, mut server) = duplex(1024);
                let mut db = Database::new(client, 0..0, Idle);
                let mut buffer = Vec::new();
                let mut queue = PostgresPipeline::new();
                queue.query("SELECT 42", &[]).unwrap();
                if malformed {
                    server.write_all(b"Z\0\0\0\x05I").await.unwrap();
                    assert!(matches!(
                        queue.run(&mut db, &mut buffer).await,
                        Err(Error::Protocol(_))
                    ));
                } else {
                    let mut run = std::pin::pin!(queue.run(&mut db, &mut buffer));
                    let mut cx = Context::from_waker(std::task::Waker::noop());
                    assert!(run.as_mut().poll(&mut cx).is_pending());
                }
                assert!(db.status().is_none());
                assert!(queue.is_empty());
                queue.query("SELECT 1", &[]).unwrap();
                let mut fresh = PostgresPipeline::new();
                fresh.query("SELECT 1", &[]).unwrap();
                assert_eq!(queue.bytes, fresh.bytes);
            }
        });
    }
}
