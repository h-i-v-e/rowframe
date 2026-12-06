use std::collections::TryReserveError;
use std::fmt;
use std::io;

use crate::{ColumnType, ParamType};

/// A query, connection, or result error. Column and parameter positions are zero based.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Io(io::Error),
    Buffer(TryReserveError),
    InvalidInput(&'static str),
    Protocol(&'static str),
    Unsupported(&'static str),
    Authentication(&'static str),
    #[cfg(feature = "postgres-tls")]
    Tls(rustls::Error),
    #[cfg(feature = "postgres-tls")]
    TlsConfiguration(&'static str),
    NullField,
    DecodeField {
        target: &'static str,
    },
    ColumnCount {
        expected: usize,
        actual: usize,
    },
    ColumnType {
        column: usize,
        expected: ColumnType,
    },
    ColumnLength {
        column: usize,
        expected: usize,
        actual: usize,
    },
    /// A query that expected zero or one row returned multiple rows.
    TooManyRows,
    ParameterCount {
        expected: usize,
        actual: usize,
    },
    ParameterType {
        parameter: usize,
        expected: ParamType,
        actual: ParamType,
    },
    Postgres {
        sqlstate: Option<[u8; 5]>,
    },
    Sqlite {
        code: i32,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(out, "database I/O failed: {error}"),
            Self::Buffer(error) => write!(out, "could not grow the result buffer: {error}"),
            Self::InvalidInput(message) => write!(out, "invalid input: {message}"),
            Self::Protocol(message) => write!(out, "invalid database response: {message}"),
            Self::Unsupported(message) => write!(out, "unsupported operation: {message}"),
            Self::Authentication(message) => {
                write!(out, "PostgreSQL authentication failed: {message}")
            }
            #[cfg(feature = "postgres-tls")]
            Self::Tls(error) => write!(out, "PostgreSQL TLS failed: {error}"),
            #[cfg(feature = "postgres-tls")]
            Self::TlsConfiguration(message) => {
                write!(out, "invalid PostgreSQL TLS configuration: {message}")
            }
            Self::NullField => out.write_str("cannot convert a SQL NULL field"),
            Self::DecodeField { target } => write!(out, "cannot decode field as {target}"),
            Self::ColumnCount { expected, actual } => {
                write!(out, "expected {expected} result columns, got {actual}")
            }
            Self::ColumnType { column, expected } => {
                write!(out, "expected result column {column} to be {expected:?}")
            }
            Self::ColumnLength {
                column,
                expected,
                actual,
            } => {
                write!(
                    out,
                    "expected {expected} bytes in result column {column}, got {actual}"
                )
            }
            Self::TooManyRows => out.write_str("expected at most one result row"),
            Self::ParameterCount { expected, actual } => {
                write!(out, "expected {expected} parameters, got {actual}")
            }
            Self::ParameterType {
                parameter,
                expected,
                actual,
            } => {
                write!(
                    out,
                    "expected parameter {parameter} to be {expected:?}, got {actual:?}"
                )
            }
            Self::Postgres { sqlstate } => {
                if let Some(code) = sqlstate
                    .as_ref()
                    .and_then(|code| std::str::from_utf8(code).ok())
                {
                    write!(out, "PostgreSQL error {code}")
                } else {
                    out.write_str("PostgreSQL error")
                }
            }
            Self::Sqlite { code } => write!(out, "SQLite error {code}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Buffer(error) => Some(error),
            #[cfg(feature = "postgres-tls")]
            Self::Tls(error) => Some(error),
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

#[cfg(feature = "postgres-tls")]
impl From<rustls::Error> for Error {
    fn from(error: rustls::Error) -> Self {
        Self::Tls(error)
    }
}
