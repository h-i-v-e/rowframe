//! A Deadpool manager for PostgreSQL connections with detachable result buffers.

use std::future::Future;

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
}

impl<F> PostgresManager<F> {
    /// Create a manager with local-only recycling.
    pub fn new(connect: F) -> Self {
        Self {
            connect,
            recycling: Recycling::Fast,
        }
    }

    /// Select how idle connections are recycled on checkout.
    pub fn with_recycling(mut self, recycling: Recycling) -> Self {
        self.recycling = recycling;
        self
    }
}

impl<F, Fut, S> Manager for PostgresManager<F>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<PooledPostgresConnection<S>, Error>> + Send,
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    type Type = PooledPostgresConnection<S>;
    type Error = Error;

    async fn create(&self) -> Result<Self::Type, Error> {
        (self.connect)().await
    }

    async fn recycle(&self, conn: &mut Self::Type, _: &Metrics) -> RecycleResult<Error> {
        match conn.transaction_status() {
            Some(PostgresTransactionStatus::Idle) => {}
            Some(_) => {
                return Err(RecycleError::message(
                    "PostgreSQL transaction is still open",
                ));
            }
            None => return Err(RecycleError::message("PostgreSQL connection is closed")),
        }

        match self.recycling {
            Recycling::Fast => Ok(()),
            Recycling::Reset => conn.reset_session().await.map_err(RecycleError::Backend),
        }
    }
}
