use std::collections::TryReserveError;
use std::fmt;
use std::io;

/// A query, connection, or result error. Column and parameter positions are zero based.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Io(io::Error),
    Buffer(TryReserveError),
    InvalidInput(&'static str),
    Protocol(&'static str),
    Unsupported(&'static str),
    NullField,
    DecodeField {
        target: &'static str,
    },
    ColumnCount {
        expected: usize,
        actual: usize,
    },
    /// A query that expected one row returned no rows.
    NoRows,
    /// A query that expected zero or one row returned multiple rows.
    TooManyRows,
    ParameterCount {
        expected: usize,
        actual: usize,
    },
    #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
    Postgres(crate::postgres::PostgresError),
    #[cfg(feature = "sqlite")]
    Sqlite(crate::sqlite::SqliteError),
}

#[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
impl Error {
    /// Borrow the PostgreSQL error when this error came from that backend.
    pub fn as_postgres(&self) -> Option<&crate::postgres::PostgresError> {
        match self {
            Self::Postgres(error) => Some(error),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(out, "database I/O failed: {error}"),
            Self::Buffer(error) => write!(out, "could not grow the result buffer: {error}"),
            Self::InvalidInput(message) => write!(out, "invalid input: {message}"),
            Self::Protocol(message) => write!(out, "invalid database response: {message}"),
            Self::Unsupported(message) => write!(out, "unsupported operation: {message}"),
            Self::NullField => out.write_str("cannot convert a SQL NULL field"),
            Self::DecodeField { target } => write!(out, "cannot decode field as {target}"),
            Self::ColumnCount { expected, actual } => {
                write!(out, "expected {expected} result columns, got {actual}")
            }
            Self::NoRows => out.write_str("expected one result row"),
            Self::TooManyRows => out.write_str("expected at most one result row"),
            Self::ParameterCount { expected, actual } => {
                write!(out, "expected {expected} parameters, got {actual}")
            }
            #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
            Self::Postgres(error) => error.fmt(out),
            #[cfg(feature = "sqlite")]
            Self::Sqlite(error) => error.fmt(out),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Buffer(error) => Some(error),
            #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
            Self::Postgres(error) => Some(error),
            #[cfg(feature = "sqlite")]
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<TryReserveError> for Error {
    fn from(error: TryReserveError) -> Self {
        Self::Buffer(error)
    }
}
