use std::collections::TryReserveError;
use std::fmt;
use std::io;

/// A query, connection, or result error. Column and parameter positions are zero based.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The transport failed while opening the session or exchanging messages.
    /// A lost connection alone cannot establish whether a write took effect.
    Io(io::Error),
    /// The allocator could not reserve the requested buffer capacity.
    Buffer(TryReserveError),
    /// An argument or configuration value failed client-side validation.
    InvalidInput(&'static str),
    /// The response framing or message sequence violated the expected protocol.
    Protocol(&'static str),
    /// The operation requires a capability this connection or codec does not provide.
    Unsupported(&'static str),
    /// SQL NULL was decoded into a required value. Decode as `Option<T>` to accept NULL.
    NullField,
    /// The field payload cannot be represented by the requested Rust type.
    DecodeField {
        /// Name of the target type or codec that rejected the bytes.
        target: &'static str,
    },
    /// The returned row width differs from the decoder’s expected width.
    ColumnCount {
        /// Number of columns required by the caller.
        expected: usize,
        /// Number of columns observed in the response.
        actual: usize,
    },
    /// A query that expected one row returned no rows.
    NoRows,
    /// A query that expected zero or one row returned multiple rows.
    TooManyRows,
    /// The supplied parameters do not match the expected number of bind slots.
    ParameterCount {
        /// Number of parameters expected by the statement.
        expected: usize,
        /// Number of parameters supplied by the caller.
        actual: usize,
    },
    #[cfg(any(unix, feature = "postgres-tcp"))]
    /// A PostgreSQL-specific authentication, server, parameter, or transaction error.
    Postgres(crate::postgres::PostgresError),
}

#[cfg(any(unix, feature = "postgres-tcp"))]
impl Error {
    /// Borrow the error returned by PostgreSQL.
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
            #[cfg(any(unix, feature = "postgres-tcp"))]
            Self::Postgres(error) => error.fmt(out),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Buffer(error) => Some(error),
            #[cfg(any(unix, feature = "postgres-tcp"))]
            Self::Postgres(error) => Some(error),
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
