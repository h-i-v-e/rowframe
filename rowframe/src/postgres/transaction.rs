use std::fmt;
use std::ops::{AsyncFnOnce, Deref, DerefMut};

use super::receive::TransactionCommand;
use super::transaction_control::{
    active_status, complete_command, complete_commit, require_idle, savepoint_sql,
};
use super::{IDENTIFIER_COMMAND_LEN, PostgresError, PostgresTransactionStatus};
use crate::Error;

use PostgresTransactionStatus::{FailedTransaction, Idle, InTransaction};
use TransactionCommand::{Begin, Release, Rollback, Savepoint};

pub(super) mod private {
    use std::future::Future;

    use super::super::ExecuteResult;
    use super::PostgresTransactionStatus;
    use crate::Error;

    pub trait Session {
        fn status(&self) -> Option<PostgresTransactionStatus>;
        fn discard(&mut self);

        fn execute_control(
            &mut self,
            sql: &str,
        ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send;
    }
}

/// A Tokio PostgreSQL connection that can be borrowed by a [`Transaction`].
///
/// Implemented by the direct and pooled PostgreSQL connections.
pub trait TransactionConnection: private::Session {}

/// A failure while finishing a PostgreSQL transaction from an operation's result.
#[derive(Debug)]
pub enum TransactionFinishError<E> {
    /// The operation failed and rollback was attempted.
    Operation {
        /// The original operation error.
        error: E,
        /// The rollback error, if PostgreSQL did not confirm rollback.
        rollback: Option<Error>,
    },
    /// The transaction could not commit and the outcome is known.
    Commit(Error),
    /// The commit outcome could not be confirmed. The error retains
    /// [`PostgresError::CommitOutcomeUnknown`] and its cause.
    CommitOutcomeUnknown(Error),
}

impl<E: fmt::Display> fmt::Display for TransactionFinishError<E> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Operation {
                error,
                rollback: Some(rollback),
            } => write!(out, "{error} (PostgreSQL rollback failed with {rollback})"),
            Self::Operation {
                error,
                rollback: None,
            } => error.fmt(out),
            Self::Commit(error) => write!(out, "PostgreSQL commit failed with {error}"),
            Self::CommitOutcomeUnknown(error) => error.fmt(out),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for TransactionFinishError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Operation { error, .. } => Some(error),
            Self::Commit(error) | Self::CommitOutcomeUnknown(error) => Some(error),
        }
    }
}

/// An open PostgreSQL transaction that exclusively borrows its connection.
///
/// The guard dereferences to its connection for queries and prepared statements.
/// Use the guard's methods for transaction control. Dropping the guard closes
/// the connection if PostgreSQL has yet to report an idle session.
///
/// # Finish an operation
///
/// [`Self::finish`] commits an `Ok` value or attempts a rollback for an `Err`.
/// Capture the operation’s result before using `?` so that an error takes
/// the rollback path while the guard is available.
///
/// ```no_run
/// use rowframe::postgres::PooledPostgresConnection;
///
/// # async fn update(db: &mut PooledPostgresConnection<tokio::net::TcpStream>)
/// #     -> Result<(), Box<dyn std::error::Error>> {
/// let mut tx = db.begin().await?;
/// let result = tx.execute_count(
///     "UPDATE account SET active = false WHERE id = $1", &[&42_i64],
/// ).await;
/// let changed = tx.finish(result).await?;
/// println!("Updated {changed} rows");
/// # Ok(())
/// # }
/// ```
///
/// Inspect [`TransactionFinishError`] to distinguish an operation error from
/// a failed commit or an unknown outcome. An unknown commit outcome needs
/// reconciliation before the operation can be safely retried.
#[must_use = "commit or roll back the PostgreSQL transaction"]
pub struct Transaction<'connection, C: TransactionConnection> {
    connection: &'connection mut C,
}

impl<'connection, C: TransactionConnection> Transaction<'connection, C> {
    pub(super) async fn start(connection: &'connection mut C, sql: &str) -> Result<Self, Error> {
        require_idle(connection.status())?;
        let mut transaction = Self { connection };
        transaction.command(sql, Begin, InTransaction).await?;
        Ok(transaction)
    }

    /// Borrow the connection for a query, command, or prepared statement.
    pub fn connection_mut(&mut self) -> &mut C {
        self.connection
    }

    /// Commit an `Ok` operation or roll back an `Err` operation.
    ///
    /// If the operation fails, the returned error retains both the operation
    /// error and any rollback error. A successful operation returns its value
    /// after PostgreSQL confirms the commit.
    /// Cancelling completion closes a connection with an unfinished exchange.
    pub async fn finish<T, E>(self, result: Result<T, E>) -> Result<T, TransactionFinishError<E>> {
        match result {
            Ok(value) => match self.commit().await {
                Ok(()) => Ok(value),
                Err(error @ Error::Postgres(PostgresError::CommitOutcomeUnknown(_))) => {
                    Err(TransactionFinishError::CommitOutcomeUnknown(error))
                }
                Err(error) => Err(TransactionFinishError::Commit(error)),
            },
            Err(error) => Err(TransactionFinishError::Operation {
                error,
                rollback: self.rollback().await.err(),
            }),
        }
    }

    /// Run an async operation that borrows this guard, then [`finish`](Self::finish).
    ///
    /// An `async fn` can be passed as the operation when a `Send` future is
    /// needed and the connection borrows its receive buffer.
    ///
    /// Dropping this future closes the connection if its transaction is still open.
    pub async fn run<T, E>(
        mut self,
        operation: impl AsyncFnOnce(&mut Transaction<'_, C>) -> Result<T, E>,
    ) -> Result<T, TransactionFinishError<E>> {
        let result = operation(&mut self).await;
        self.finish(result).await
    }

    /// Commit the transaction and leave the connection ready for reuse.
    ///
    /// A transaction in a failed state is rolled back and returns
    /// [`PostgresError::TransactionRolledBack`]. A connection failure while
    /// awaiting the commit result returns [`PostgresError::CommitOutcomeUnknown`].
    /// Cancelling an in-progress commit closes the connection and can leave the
    /// outcome unknown.
    pub async fn commit(self) -> Result<(), Error> {
        if active_status(self.connection.status())? == FailedTransaction {
            self.rollback().await?;
            return Err(PostgresError::TransactionRolledBack.into());
        }

        let result = self.connection.execute_control("COMMIT").await;
        complete_commit(result, self.connection.status(), || {
            self.connection.discard();
        })
    }

    /// Roll back the transaction and leave the connection ready for reuse.
    pub async fn rollback(mut self) -> Result<(), Error> {
        active_status(self.connection.status())?;
        self.command("ROLLBACK", Rollback, Idle).await
    }

    /// Create a named savepoint in the transaction.
    ///
    /// Names are quoted as PostgreSQL identifiers and must occupy 1–63 bytes.
    pub async fn savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.savepoint_command("SAVEPOINT ", Savepoint, name).await
    }

    /// Roll back to a savepoint, keeping it available for later use.
    ///
    /// This can recover a failed transaction. Savepoints created after the
    /// named savepoint are discarded.
    pub async fn rollback_to(&mut self, name: &str) -> Result<(), Error> {
        self.savepoint_command("ROLLBACK TO SAVEPOINT ", Rollback, name)
            .await
    }

    /// Release a savepoint and any savepoints created after it.
    pub async fn release_savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.savepoint_command("RELEASE SAVEPOINT ", Release, name)
            .await
    }

    async fn savepoint_command(
        &mut self,
        prefix: &str,
        tag: TransactionCommand,
        name: &str,
    ) -> Result<(), Error> {
        active_status(self.connection.status())?;
        let mut buffer = [0; IDENTIFIER_COMMAND_LEN];
        let sql = savepoint_sql(prefix, name, &mut buffer)?;
        self.command(sql, tag, InTransaction).await
    }

    async fn command(
        &mut self,
        sql: &str,
        tag: TransactionCommand,
        status: PostgresTransactionStatus,
    ) -> Result<(), Error> {
        let result = self.connection.execute_control(sql).await?;
        complete_command(result, self.connection.status(), tag, status, || {
            self.connection.discard();
        })
    }
}

impl<C: TransactionConnection> Deref for Transaction<'_, C> {
    type Target = C;

    fn deref(&self) -> &Self::Target {
        self.connection
    }
}

impl<C: TransactionConnection> DerefMut for Transaction<'_, C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection_mut()
    }
}

impl<C: TransactionConnection> Drop for Transaction<'_, C> {
    fn drop(&mut self) {
        if self.connection.status() != Some(Idle) {
            self.connection.discard();
        }
    }
}
