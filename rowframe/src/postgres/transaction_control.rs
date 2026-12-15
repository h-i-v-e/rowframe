use super::receive::TransactionCommand;
use super::{
    ExecuteResult, IDENTIFIER_COMMAND_LEN, PostgresError, PostgresTransactionStatus,
    identifier_command,
};
use crate::Error;

use PostgresTransactionStatus::{FailedTransaction, Idle, InTransaction};
use TransactionCommand::{Commit, Rollback};

pub(super) const BEGIN_COMMAND_LEN: usize =
    "BEGIN ISOLATION LEVEL READ UNCOMMITTED READ WRITE".len();

/// An isolation level for a PostgreSQL transaction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IsolationLevel {
    /// Request `READ UNCOMMITTED`. PostgreSQL gives it read-committed semantics.
    ReadUncommitted,
    /// Each statement sees rows committed before that statement began.
    ReadCommitted,
    /// Keep the transaction snapshot stable across successive reads.
    RepeatableRead,
    /// Request a serializable outcome. Conflicting transactions may need a complete retry.
    Serializable,
}

/// Settings applied when starting a PostgreSQL transaction.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TransactionOptions {
    isolation_level: Option<IsolationLevel>,
    read_only: Option<bool>,
}

impl TransactionOptions {
    /// Use the session defaults for isolation and access mode.
    pub const fn new() -> Self {
        Self {
            isolation_level: None,
            read_only: None,
        }
    }

    /// Set the isolation level for this transaction.
    pub const fn isolation_level(mut self, level: IsolationLevel) -> Self {
        self.isolation_level = Some(level);
        self
    }

    /// Choose read-only (`true`) or read-write (`false`) access.
    pub const fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = Some(read_only);
        self
    }

    pub(super) fn begin_sql(self, buffer: &mut [u8; BEGIN_COMMAND_LEN]) -> &str {
        let isolation = match self.isolation_level {
            None => "",
            Some(IsolationLevel::ReadUncommitted) => " ISOLATION LEVEL READ UNCOMMITTED",
            Some(IsolationLevel::ReadCommitted) => " ISOLATION LEVEL READ COMMITTED",
            Some(IsolationLevel::RepeatableRead) => " ISOLATION LEVEL REPEATABLE READ",
            Some(IsolationLevel::Serializable) => " ISOLATION LEVEL SERIALIZABLE",
        };
        let access = match self.read_only {
            None => "",
            Some(true) => " READ ONLY",
            Some(false) => " READ WRITE",
        };
        let mut end = 0;
        for part in ["BEGIN", isolation, access] {
            buffer[end..end + part.len()].copy_from_slice(part.as_bytes());
            end += part.len();
        }
        std::str::from_utf8(&buffer[..end]).expect("transaction options contain only ASCII")
    }
}

pub(super) fn require_idle(status: Option<PostgresTransactionStatus>) -> Result<(), Error> {
    match status {
        Some(Idle) => Ok(()),
        Some(InTransaction | FailedTransaction) => {
            Err(PostgresError::TransactionAlreadyOpen.into())
        }
        None => Err(closed()),
    }
}

pub(super) fn active_status(
    status: Option<PostgresTransactionStatus>,
) -> Result<PostgresTransactionStatus, Error> {
    match status {
        Some(status @ (InTransaction | FailedTransaction)) => Ok(status),
        Some(Idle) => Err(PostgresError::TransactionNotActive.into()),
        None => Err(closed()),
    }
}

pub(super) fn savepoint_sql<'a>(
    prefix: &str,
    name: &str,
    buffer: &'a mut [u8; IDENTIFIER_COMMAND_LEN],
) -> Result<&'a str, Error> {
    identifier_command(prefix, name, buffer).ok_or(Error::InvalidInput(
        "PostgreSQL savepoint names must occupy 1–63 bytes and contain no NUL",
    ))
}

pub(super) fn complete_command(
    result: ExecuteResult,
    status: Option<PostgresTransactionStatus>,
    expected_tag: TransactionCommand,
    expected_status: PostgresTransactionStatus,
    discard: impl FnOnce(),
) -> Result<(), Error> {
    if result.command_is(expected_tag) && status == Some(expected_status) {
        Ok(())
    } else {
        discard();
        Err(unexpected_completion())
    }
}

pub(super) fn complete_commit(
    result: Result<ExecuteResult, Error>,
    status: Option<PostgresTransactionStatus>,
    discard: impl FnOnce(),
) -> Result<(), Error> {
    match (result, status) {
        (Ok(result), Some(Idle)) if result.command_is(Commit) => Ok(()),
        (Ok(result), Some(Idle)) if result.command_is(Rollback) => {
            Err(PostgresError::TransactionRolledBack.into())
        }
        (Err(error), Some(_)) => Err(error),
        (Err(error), None) => Err(PostgresError::CommitOutcomeUnknown(Box::new(error)).into()),
        (Ok(_), _) => {
            discard();
            Err(PostgresError::CommitOutcomeUnknown(Box::new(unexpected_completion())).into())
        }
    }
}

fn closed() -> Error {
    Error::Protocol("PostgreSQL connection is closed")
}

fn unexpected_completion() -> Error {
    Error::Protocol("unexpected PostgreSQL transaction command completion")
}
