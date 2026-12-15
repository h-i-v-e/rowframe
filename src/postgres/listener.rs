use std::collections::VecDeque;
use std::ops::Range;
#[cfg(unix)]
use std::path::Path;

use tokio::io::{AsyncRead, AsyncWrite};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpStream, ToSocketAddrs};
#[cfg(feature = "postgres-async-tls")]
use tokio_rustls::client::TlsStream;

#[cfg(feature = "postgres-async-tls")]
use super::PostgresTlsConfig;
use super::asynchronous::{Database, read_frame};
use super::receive::{
    Phase, Reader, ResultMode, c_string, read_parameter_status, read_server_error,
};
use super::{
    AsyncPostgresConnection, IDENTIFIER_COMMAND_LEN, PostgresCredentials, PostgresFormat,
    PostgresStartupOptions, identifier_command, query_message,
};
use crate::Error;

/// A notification from a PostgreSQL session listening on the same database.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PostgresNotification {
    process_id: i32,
    channel: Box<str>,
    payload: Box<str>,
}

impl PostgresNotification {
    /// The backend process that sent the notification.
    pub fn process_id(&self) -> i32 {
        self.process_id
    }

    /// The notification channel.
    pub fn channel(&self) -> &str {
        &self.channel
    }

    /// The message sent with the notification. It can be empty.
    pub fn payload(&self) -> &str {
        &self.payload
    }
}

/// A dedicated async connection for PostgreSQL `LISTEN` and `NOTIFY`.
///
/// On a receive error, open a new listener, subscribe again, and then check
/// durable work in the database before waiting for more notifications.
///
/// Notifications are transient. Subscribe before checking the current
/// state on a separate query connection, then use each notification as
/// a reason to check for work again.
///
/// ```no_run
/// use rowframe::{Error, postgres::PostgresListener};
///
/// # async fn wait(listener: &mut PostgresListener<tokio::net::TcpStream>) -> Result<(), Error> {
/// listener.listen("account_changed").await?;
/// let event = listener.recv().await?;
/// println!("{} {}", event.channel(), event.payload());
/// listener.unlisten("account_changed").await?;
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct PostgresListener<S> {
    database: Database<S>,
    buffer: Vec<u8>,
    pending: VecDeque<PostgresNotification>,
}

impl PostgresListener<TcpStream> {
    /// Connect over plain TCP.
    pub async fn connect_tcp(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
    ) -> Result<Self, Error> {
        Self::connect_tcp_with_options(addr, credentials, PostgresStartupOptions::default()).await
    }

    /// Connect over plain TCP with optional PostgreSQL startup settings.
    pub async fn connect_tcp_with_options(
        addr: impl ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
    ) -> Result<Self, Error> {
        let mut buffer = Vec::new();
        let database = AsyncPostgresConnection::connect_tcp_with_options(
            addr,
            credentials,
            options,
            &mut buffer,
        )
        .await?
        .database;
        Ok(Self::from_connected(database, buffer))
    }
}

#[cfg(unix)]
impl PostgresListener<UnixStream> {
    /// Connect to the PostgreSQL Unix socket file at `path`.
    pub async fn connect_unix(
        path: impl AsRef<Path>,
        credentials: PostgresCredentials<'_>,
    ) -> Result<Self, Error> {
        Self::connect_unix_with_options(path, credentials, PostgresStartupOptions::default()).await
    }

    /// Connect over a Unix-domain socket with optional PostgreSQL startup settings.
    pub async fn connect_unix_with_options(
        path: impl AsRef<Path>,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
    ) -> Result<Self, Error> {
        let mut buffer = Vec::new();
        let database = AsyncPostgresConnection::connect_unix_with_options(
            path,
            credentials,
            options,
            &mut buffer,
        )
        .await?
        .database;
        Ok(Self::from_connected(database, buffer))
    }
}

#[cfg(feature = "postgres-async-tls")]
impl PostgresListener<TlsStream<TcpStream>> {
    /// Connect over TLS with the same certificate checks as an async query connection.
    pub async fn connect_tls(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        tls_config: &PostgresTlsConfig,
    ) -> Result<Self, Error> {
        Self::connect_tls_with_options(
            addr,
            server_name,
            credentials,
            PostgresStartupOptions::default(),
            tls_config,
        )
        .await
    }

    /// Connect over verified TLS with optional PostgreSQL startup settings.
    pub async fn connect_tls_with_options(
        addr: impl ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        options: PostgresStartupOptions<'_>,
        tls_config: &PostgresTlsConfig,
    ) -> Result<Self, Error> {
        let mut buffer = Vec::new();
        let database = AsyncPostgresConnection::connect_tls_with_options(
            addr,
            server_name,
            credentials,
            options,
            tls_config,
            &mut buffer,
        )
        .await?
        .database;
        Ok(Self::from_connected(database, buffer))
    }
}

impl<S> PostgresListener<S> {
    pub(super) fn from_connected(database: Database<S>, buffer: Vec<u8>) -> Self {
        Self {
            database,
            buffer,
            pending: VecDeque::new(),
        }
    }

    /// Wrap the connected stream while retaining subscriptions and notifications.
    ///
    /// The wrapper must continue reading and writing the same PostgreSQL session.
    /// A closed listener stays closed and does not call `map`.
    pub fn map_stream<T>(self, map: impl FnOnce(S) -> T) -> PostgresListener<T> {
        let Self {
            database,
            buffer,
            pending,
        } = self;
        PostgresListener {
            database: database.map_stream(map),
            buffer,
            pending,
        }
    }

    /// Whether the listener has detected that its connection is closed.
    pub fn is_closed(&self) -> bool {
        self.database.stream.is_none()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> PostgresListener<S> {
    /// Subscribe to an exact, case-sensitive channel name.
    ///
    /// The subscription is active when this returns successfully. Dropping
    /// the future during the command closes the connection.
    pub async fn listen(&mut self, channel: &str) -> Result<(), Error> {
        self.channel_command("LISTEN ", channel).await
    }

    /// Unsubscribe from a channel. Previously received messages can still be queued.
    /// Dropping the future during the command closes the connection.
    pub async fn unlisten(&mut self, channel: &str) -> Result<(), Error> {
        self.channel_command("UNLISTEN ", channel).await
    }

    /// Unsubscribe from all channels. Previously received messages can still be queued.
    /// Dropping the future during the command closes the connection.
    pub async fn unlisten_all(&mut self) -> Result<(), Error> {
        self.command("UNLISTEN *").await
    }

    async fn channel_command(&mut self, prefix: &str, channel: &str) -> Result<(), Error> {
        let mut buffer = [0; IDENTIFIER_COMMAND_LEN];
        let sql = identifier_command(prefix, channel, &mut buffer).ok_or(Error::InvalidInput(
            "PostgreSQL notification channels must occupy 1–63 bytes and contain no NUL",
        ))?;
        self.command(sql).await
    }

    async fn command(&mut self, sql: &str) -> Result<(), Error> {
        let message = query_message(sql, &[], &[], PostgresFormat::Binary.into())?;
        let pending = &mut self.pending;
        self.database
            .exchange_with_notifications(
                &mut self.buffer,
                Phase::ParseQuery,
                ResultMode::Command,
                message,
                |body| {
                    pending.push_back(decode_notification(body)?);
                    Ok(())
                },
            )
            .await?
            .command()?;
        Ok(())
    }

    /// Wait for the next notification.
    ///
    /// Cancelling the wait keeps unread bytes for the next call. An error
    /// closes the connection so the caller can reconnect and resubscribe.
    pub async fn recv(&mut self) -> Result<PostgresNotification, Error> {
        if let Some(notification) = self.pending.pop_front() {
            return Ok(notification);
        }
        let result = self.recv_from_socket().await;
        if result.is_err() {
            self.database.discard();
        }
        result
    }

    async fn recv_from_socket(&mut self) -> Result<PostgresNotification, Error> {
        let stream = self
            .database
            .stream
            .as_mut()
            .ok_or(Error::Protocol("PostgreSQL listener is closed"))?;
        let mut read = ListenerRead::new(&mut self.buffer, &mut self.database.unread);
        loop {
            let frame = read_frame(stream, &mut read.reader).await?;
            match frame.tag {
                b'A' => return decode_notification(frame.body),
                b'N' => {}
                b'S' => read_parameter_status(frame.body)?,
                b'E' => return Err(read_server_error(frame.body)?),
                _ => return Err(Error::Protocol("unexpected PostgreSQL listener frame")),
            }
        }
    }
}

struct ListenerRead<'a> {
    reader: Reader<'a>,
    unread: &'a mut Range<usize>,
}

impl<'a> ListenerRead<'a> {
    fn new(buffer: &'a mut Vec<u8>, unread: &'a mut Range<usize>) -> Self {
        let reader = Reader::new(buffer, std::mem::take(unread));
        Self { reader, unread }
    }
}

impl Drop for ListenerRead<'_> {
    fn drop(&mut self) {
        // A cancelled wait may have read only part of the next frame.
        *self.unread = self.reader.unread();
    }
}

fn decode_notification(body: &[u8]) -> Result<PostgresNotification, Error> {
    let invalid = Error::Protocol("invalid PostgreSQL NotificationResponse");
    let Some((process_id, fields)) = body.split_first_chunk::<4>() else {
        return Err(invalid);
    };
    let Some((channel, fields)) = c_string(fields) else {
        return Err(invalid);
    };
    let Some((payload, [])) = c_string(fields) else {
        return Err(invalid);
    };
    let (Ok(channel), Ok(payload)) = (std::str::from_utf8(channel), std::str::from_utf8(payload))
    else {
        return Err(invalid);
    };
    Ok(PostgresNotification {
        process_id: i32::from_be_bytes(*process_id),
        channel: channel.into(),
        payload: payload.into(),
    })
}

#[cfg(test)]
mod tests {
    use std::future::{Future, poll_fn};
    use std::pin::pin;
    use std::task::Poll;
    use std::time::Duration;

    use tokio::io::{AsyncWriteExt, DuplexStream, duplex};
    use tokio::runtime::Builder;
    use tokio::time::timeout;

    use super::*;
    use crate::postgres::PostgresTransactionStatus;

    fn listener(stream: DuplexStream) -> PostgresListener<DuplexStream> {
        PostgresListener::from_connected(
            Database::new(stream, 0..0, PostgresTransactionStatus::Idle),
            Vec::new(),
        )
    }

    fn notification(payload: &[u8]) -> Vec<u8> {
        let mut wire = vec![b'A'];
        let length = 4 + 4 + b"worker\0".len() + payload.len() + 1;
        wire.extend_from_slice(&(length as i32).to_be_bytes());
        wire.extend_from_slice(b"\0\0\0\x2aworker\0");
        wire.extend_from_slice(payload);
        wire.push(0);
        wire
    }

    #[test]
    fn validates_notification_fields() {
        let frame = notification("É".as_bytes());
        let valid = decode_notification(&frame[5..]).unwrap();
        assert_eq!(valid.process_id(), 42);
        assert_eq!(valid.channel(), "worker");
        assert_eq!(valid.payload(), "É");

        assert!(decode_notification(&frame[5..frame.len() - 1]).is_err());
        assert!(decode_notification(&notification(&[0xff])[5..]).is_err());
        assert!(decode_notification(&notification(b"extra\0field")[5..]).is_err());
    }

    #[test]
    fn cancelled_receive_preserves_a_partial_frame() {
        Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let (client, mut server) = duplex(128);
                let mut listener = listener(client);
                let first = notification(b"first");
                server.write_all(&first[..7]).await.unwrap();
                {
                    let mut receive = pin!(listener.recv());
                    poll_fn(|cx| {
                        assert!(receive.as_mut().poll(cx).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                }
                assert_eq!(listener.database.unread.len(), 7);
                assert!(!listener.is_closed());

                server.write_all(&first[7..]).await.unwrap();
                server.write_all(&notification(b"second")).await.unwrap();
                let first = timeout(Duration::from_secs(1), listener.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let second = timeout(Duration::from_secs(1), listener.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!((first.payload(), second.payload()), ("first", "second"));
            });
    }

    #[test]
    fn mapping_stream_preserves_buffered_notifications() {
        Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let (client, mut server) = duplex(128);
                let mut listener = listener(client);
                let mut reply = notification(b"during");
                reply.extend_from_slice(b"1\0\0\0\x042\0\0\0\x04C\0\0\0\x0bLISTEN\0Z\0\0\0\x05I");
                reply.extend_from_slice(&notification(b"after"));
                server.write_all(&reply).await.unwrap();

                listener.listen("worker").await.unwrap();
                let mut listener = listener.map_stream(Box::new);
                let first = timeout(Duration::from_secs(1), listener.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let second = timeout(Duration::from_secs(1), listener.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!((first.payload(), second.payload()), ("during", "after"));
            });
    }
}
