use std::fmt;
use std::future::Future;
use std::io;
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;

use deadpool::managed::{Manager, Metrics, Object, Pool, PoolError, RecycleError, RecycleResult};
use tokio::sync::Semaphore;

use super::AsyncSqliteConnection;
use crate::Error;

type ConnectFuture = Pin<Box<dyn Future<Output = Result<AsyncSqliteConnection, Error>> + Send>>;
type Connect = dyn Fn() -> ConnectFuture + Send + Sync;

/// A bounded pool of async SQLite worker connections.
///
/// The factory runs once per physical connection and can configure pragmas and
/// hooks. Use a maximum size of one when the factory opens a private in-memory
/// database. SQLite connection-local settings persist across checkouts.
#[derive(Clone)]
pub struct AsyncSqlitePool {
    pool: Pool<SqliteManager>,
}

impl AsyncSqlitePool {
    /// Create a pool whose workers are opened on demand.
    pub fn new<F, Fut>(max_size: NonZeroUsize, connect: F) -> Result<Self, Error>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<AsyncSqliteConnection, Error>> + Send + 'static,
    {
        if max_size.get() > Semaphore::MAX_PERMITS {
            return Err(Error::InvalidInput(
                "SQLite pool size exceeds runtime limit",
            ));
        }
        let manager = SqliteManager {
            connect: Box::new(move || Box::pin(connect())),
        };
        let pool = Pool::builder(manager)
            .max_size(max_size.get())
            .build()
            .map_err(io::Error::other)?;
        Ok(Self { pool })
    }

    /// Acquire an exclusive connection, waiting while all workers are in use.
    pub async fn acquire(&self) -> Result<AsyncSqlitePoolConnection, Error> {
        let mut connection = self.pool.get().await.map_err(|error| match error {
            PoolError::Backend(error) => error,
            PoolError::Closed => {
                io::Error::new(io::ErrorKind::BrokenPipe, "SQLite pool is closed").into()
            }
            error => io::Error::other(error).into(),
        })?;

        // Once checked out, cancellation returns this object to the pool. The
        // next checkout repeats this check if the cleanup was interrupted.
        let reset = async {
            if !connection.is_autocommit().await? {
                connection.batch_execute("ROLLBACK").await?;
            }
            Ok::<_, Error>(())
        };
        if let Err(error) = reset.await {
            drop(Object::take(connection));
            return Err(error);
        }
        Ok(AsyncSqlitePoolConnection(connection))
    }

    /// Close idle workers and stop future checkouts on every clone of the pool.
    pub fn close(&self) {
        self.pool.close();
    }
}

/// An exclusive checkout that returns to the pool on drop.
#[must_use]
pub struct AsyncSqlitePoolConnection(Object<SqliteManager>);

impl fmt::Debug for AsyncSqlitePoolConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AsyncSqlitePoolConnection")
            .field(&**self)
            .finish()
    }
}

impl Deref for AsyncSqlitePoolConnection {
    type Target = AsyncSqliteConnection;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for AsyncSqlitePoolConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

struct SqliteManager {
    connect: Box<Connect>,
}

impl Manager for SqliteManager {
    type Type = AsyncSqliteConnection;
    type Error = Error;

    async fn create(&self) -> Result<Self::Type, Error> {
        (self.connect)().await
    }

    async fn recycle(&self, conn: &mut Self::Type, _: &Metrics) -> RecycleResult<Error> {
        if conn.is_closed() {
            return Err(RecycleError::message("SQLite worker is closed"));
        }
        Ok(())
    }
}
