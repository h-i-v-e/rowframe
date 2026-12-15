use std::ops::{Deref, DerefMut};

use super::receive::TransactionCommand;
use super::transaction_control::{
    active_status, complete_command, complete_commit, require_idle, savepoint_sql,
};
use super::{IDENTIFIER_COMMAND_LEN, PostgresConnection, PostgresError, PostgresTransactionStatus};
use crate::Error;

use PostgresTransactionStatus::{FailedTransaction, Idle, InTransaction};
use TransactionCommand::{Begin, Release, Rollback, Savepoint};

/// An open transaction on a blocking PostgreSQL connection.
///
/// The guard dereferences to the connection for queries and execution. Use the
/// guard's methods for transaction control. Dropping an unfinished transaction
/// closes the connection so PostgreSQL can roll it back.
#[must_use = "commit or roll back the PostgreSQL transaction"]
pub struct BlockingTransaction<'connection, 'buffer> {
    connection: &'connection mut PostgresConnection<'buffer>,
}

impl<'connection, 'buffer> BlockingTransaction<'connection, 'buffer> {
    pub(super) fn start(
        connection: &'connection mut PostgresConnection<'buffer>,
        sql: &str,
    ) -> Result<Self, Error> {
        require_idle(connection.transaction_status())?;
        let mut transaction = Self { connection };
        transaction.command(sql, Begin, InTransaction)?;
        Ok(transaction)
    }

    /// Borrow the connection for queries, commands, or prepared statements.
    pub fn connection_mut(&mut self) -> &mut PostgresConnection<'buffer> {
        self.connection
    }

    /// Commit the transaction and leave the connection ready for reuse.
    ///
    /// A failed transaction is rolled back and returns
    /// [`PostgresError::TransactionRolledBack`]. If the connection fails while
    /// awaiting confirmation, returns [`PostgresError::CommitOutcomeUnknown`].
    pub fn commit(self) -> Result<(), Error> {
        if active_status(self.connection.transaction_status())? == FailedTransaction {
            self.rollback()?;
            return Err(PostgresError::TransactionRolledBack.into());
        }
        let result = self.connection.execute("COMMIT", &[]);
        complete_commit(result, self.connection.transaction_status(), || {
            self.connection.discard();
        })
    }

    /// Roll back the transaction and leave the connection ready for reuse.
    pub fn rollback(mut self) -> Result<(), Error> {
        active_status(self.connection.transaction_status())?;
        self.command("ROLLBACK", Rollback, Idle)
    }

    /// Create a savepoint with a quoted PostgreSQL identifier.
    pub fn savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.savepoint_command("SAVEPOINT ", Savepoint, name)
    }

    /// Roll back to a savepoint and keep it available for later use.
    pub fn rollback_to(&mut self, name: &str) -> Result<(), Error> {
        self.savepoint_command("ROLLBACK TO SAVEPOINT ", Rollback, name)
    }

    /// Release a savepoint and any savepoints created after it.
    pub fn release_savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.savepoint_command("RELEASE SAVEPOINT ", Release, name)
    }

    fn savepoint_command(
        &mut self,
        prefix: &str,
        tag: TransactionCommand,
        name: &str,
    ) -> Result<(), Error> {
        active_status(self.connection.transaction_status())?;
        let mut buffer = [0; IDENTIFIER_COMMAND_LEN];
        let sql = savepoint_sql(prefix, name, &mut buffer)?;
        self.command(sql, tag, InTransaction)
    }

    fn command(
        &mut self,
        sql: &str,
        tag: TransactionCommand,
        status: PostgresTransactionStatus,
    ) -> Result<(), Error> {
        let result = self.connection.execute(sql, &[])?;
        complete_command(
            result,
            self.connection.transaction_status(),
            tag,
            status,
            || self.connection.discard(),
        )
    }
}

impl<'buffer> Deref for BlockingTransaction<'_, 'buffer> {
    type Target = PostgresConnection<'buffer>;

    fn deref(&self) -> &Self::Target {
        self.connection
    }
}

impl DerefMut for BlockingTransaction<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection
    }
}

impl Drop for BlockingTransaction<'_, '_> {
    fn drop(&mut self) {
        if self.connection.transaction_status() != Some(Idle) {
            self.connection.discard();
        }
    }
}
