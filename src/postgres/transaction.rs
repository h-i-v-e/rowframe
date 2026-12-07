use std::ops::{Deref, DerefMut};

use super::receive::TransactionCommand;
use super::{IDENTIFIER_COMMAND_LEN, PostgresError, PostgresTransactionStatus, identifier_command};
use crate::Error;

use PostgresTransactionStatus::{FailedTransaction, Idle, InTransaction};
use TransactionCommand::{Begin, Commit, Release, Rollback, Savepoint};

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

/// An open PostgreSQL transaction that exclusively borrows its connection.
///
/// The guard dereferences to its connection for queries and prepared statements.
/// Use the guard's methods for transaction control. Dropping the guard closes
/// the connection if PostgreSQL has yet to report an idle session.
#[must_use = "commit or roll back the PostgreSQL transaction"]
pub struct Transaction<'connection, C: TransactionConnection> {
    connection: &'connection mut C,
}

impl<'connection, C: TransactionConnection> Transaction<'connection, C> {
    pub(super) async fn start(connection: &'connection mut C) -> Result<Self, Error> {
        if connection.status().ok_or_else(closed)? != Idle {
            return Err(PostgresError::TransactionAlreadyOpen.into());
        }
        let mut transaction = Self { connection };
        transaction.command("BEGIN", Begin, InTransaction).await?;
        Ok(transaction)
    }

    /// Borrow the connection for a query, command, or prepared statement.
    pub fn connection_mut(&mut self) -> &mut C {
        self.connection
    }

    /// Commit the transaction and leave the connection ready for reuse.
    ///
    /// A transaction in a failed state is rolled back and returns
    /// [`PostgresError::TransactionRolledBack`]. A connection failure while
    /// awaiting the commit result returns [`PostgresError::CommitOutcomeUnknown`].
    /// Cancelling an in-progress commit closes the connection and can leave the
    /// outcome unknown.
    pub async fn commit(self) -> Result<(), Error> {
        if self.active_status()? == FailedTransaction {
            self.rollback().await?;
            return Err(PostgresError::TransactionRolledBack.into());
        }

        let result = self.connection.execute_control("COMMIT").await;
        match (result, self.connection.status()) {
            (Ok(result), Some(Idle)) if result.command_is(Commit) => Ok(()),
            (Ok(result), Some(Idle)) if result.command_is(Rollback) => {
                Err(PostgresError::TransactionRolledBack.into())
            }
            (Err(error), Some(_)) => Err(error),
            (Err(error), None) => Err(PostgresError::CommitOutcomeUnknown(Box::new(error)).into()),
            (Ok(_), _) => {
                self.connection.discard();
                Err(PostgresError::CommitOutcomeUnknown(Box::new(unexpected_completion())).into())
            }
        }
    }

    /// Roll back the transaction and leave the connection ready for reuse.
    pub async fn rollback(mut self) -> Result<(), Error> {
        self.active_status()?;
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

    fn active_status(&self) -> Result<PostgresTransactionStatus, Error> {
        match self.connection.status() {
            Some(status @ (InTransaction | FailedTransaction)) => Ok(status),
            Some(Idle) => Err(PostgresError::TransactionNotActive.into()),
            None => Err(closed()),
        }
    }

    async fn savepoint_command(
        &mut self,
        prefix: &str,
        tag: TransactionCommand,
        name: &str,
    ) -> Result<(), Error> {
        self.active_status()?;
        let mut buffer = [0; IDENTIFIER_COMMAND_LEN];
        let sql = identifier_command(prefix, name, &mut buffer).ok_or(Error::InvalidInput(
            "PostgreSQL savepoint names must occupy 1–63 bytes and contain no NUL",
        ))?;
        self.command(sql, tag, InTransaction).await
    }

    async fn command(
        &mut self,
        sql: &str,
        tag: TransactionCommand,
        status: PostgresTransactionStatus,
    ) -> Result<(), Error> {
        let result = self.connection.execute_control(sql).await?;
        if result.command_is(tag) && self.connection.status() == Some(status) {
            Ok(())
        } else {
            self.connection.discard();
            Err(unexpected_completion())
        }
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

fn closed() -> Error {
    Error::Protocol("PostgreSQL connection is closed")
}

fn unexpected_completion() -> Error {
    Error::Protocol("unexpected PostgreSQL transaction command completion")
}
