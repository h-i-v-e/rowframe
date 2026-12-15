//! A Deadpool manager for PostgreSQL connections with detachable result buffers.

use std::future::Future;
use std::time::Duration;

use ::deadpool::managed::{Manager, Metrics, RecycleError, RecycleResult};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{PooledPostgresConnection, PostgresTransactionStatus};
use crate::Error;

/// Recycling policy for a healthy connection outside a transaction.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Recycling {
    /// Check local state only. Session settings and prepared statements persist.
    /// A remote disconnect can surface on the next query.
    #[default]
    Fast,
    /// Check that the server still responds, preserving session settings and
    /// prepared statements. This sends one PostgreSQL Sync message.
    Verify,
    /// Execute `DISCARD ALL` before reuse. This costs one round trip and
    /// clears session settings, temporary tables, and prepared statements.
    Reset,
}

/// Creates pooled rowframe connections for Deadpool.
///
/// The factory runs when a physical connection is opened. It can select its
/// transport, obtain fresh credentials, and share the limits of a `BufferPool`.
pub struct PostgresManager<F> {
    connect: F,
    recycling: Recycling,
    max_lifetime: Option<Duration>,
    idle_timeout: Option<Duration>,
}

impl<F> PostgresManager<F> {
    /// Create a manager with local-only recycling.
    pub fn new(connect: F) -> Self {
        Self {
            connect,
            recycling: Recycling::Fast,
            max_lifetime: None,
            idle_timeout: None,
        }
    }

    /// Select how idle connections are recycled on checkout.
    pub fn with_recycling(mut self, recycling: Recycling) -> Self {
        self.recycling = recycling;
        self
    }

    /// Discard a connection exceeding this age at its next checkout.
    pub fn with_max_lifetime(mut self, max_lifetime: Duration) -> Self {
        self.max_lifetime = Some(max_lifetime);
        self
    }

    /// Discard connections at checkout after this interval has elapsed since
    /// the last checkout or creation. Deadpool's timestamp includes any time
    /// a caller held the previous checkout.
    pub fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = Some(idle_timeout);
        self
    }

    /// Access the connection factory, for example to open a dedicated listener
    /// with the same settings.
    pub fn factory(&self) -> &F {
        &self.connect
    }
}

/// Opens a fresh PostgreSQL connection for the pool.
///
/// Closures returning a sendable future implement this trait automatically.
/// A named factory can borrow its settings while connecting.
pub trait PostgresConnectionFactory: Send + Sync {
    /// Connected transport used by each physical session, such as a Tokio TCP stream.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send;

    /// Open and authenticate one session for the pool.
    ///
    /// The factory can refresh short-lived credentials on each call. Returning
    /// an error fails this creation attempt before a connection enters the pool.
    fn connect(
        &self,
    ) -> impl Future<Output = Result<PooledPostgresConnection<Self::Stream>, Error>> + Send;
}

impl<F, Fut, S> PostgresConnectionFactory for F
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<PooledPostgresConnection<S>, Error>> + Send,
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    type Stream = S;

    async fn connect(&self) -> Result<PooledPostgresConnection<S>, Error> {
        self().await
    }
}

impl<F: PostgresConnectionFactory> Manager for PostgresManager<F> {
    type Type = PooledPostgresConnection<F::Stream>;
    type Error = Error;

    async fn create(&self) -> Result<Self::Type, Error> {
        self.connect.connect().await
    }

    async fn recycle(&self, conn: &mut Self::Type, metrics: &Metrics) -> RecycleResult<Error> {
        idle(conn.transaction_status())?;
        #[cfg(not(target_arch = "wasm32"))]
        if self
            .max_lifetime
            .is_some_and(|lifetime| metrics.age() >= lifetime)
            || self
                .idle_timeout
                .is_some_and(|timeout| metrics.last_used() >= timeout)
        {
            return Err(RecycleError::message("PostgreSQL connection expired"));
        }
        #[cfg(target_arch = "wasm32")]
        let _ = metrics;

        match self.recycling {
            Recycling::Fast => Ok(()),
            Recycling::Verify => {
                conn.verify_connection().await?;
                idle(conn.transaction_status())
            }
            Recycling::Reset => conn.reset_session().await.map_err(RecycleError::Backend),
        }
    }
}

fn idle(status: Option<PostgresTransactionStatus>) -> RecycleResult<Error> {
    match status {
        Some(PostgresTransactionStatus::Idle) => Ok(()),
        Some(_) => Err(RecycleError::message(
            "PostgreSQL transaction is still open",
        )),
        None => Err(RecycleError::message("PostgreSQL connection is closed")),
    }
}
