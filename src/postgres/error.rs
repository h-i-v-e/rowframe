use std::fmt;

use super::ParamType;
use crate::Error;

/// An error specific to a PostgreSQL connection or server.
#[derive(Debug)]
#[non_exhaustive]
pub enum PostgresError {
    /// Authentication failed.
    Authentication(&'static str),
    /// The session already has an open or failed transaction.
    #[cfg(feature = "postgres-async")]
    TransactionAlreadyOpen,
    /// The guarded transaction has already ended.
    #[cfg(feature = "postgres-async")]
    TransactionNotActive,
    /// PostgreSQL rolled the transaction back instead of committing it.
    #[cfg(feature = "postgres-async")]
    TransactionRolledBack,
    /// The connection failed before the result of `COMMIT` could be confirmed.
    #[cfg(feature = "postgres-async")]
    CommitOutcomeUnknown(Box<Error>),
    /// TLS connection or certificate validation failed.
    #[cfg(feature = "postgres-tls")]
    Tls(rustls::Error),
    /// The supplied TLS trust configuration was invalid.
    #[cfg(feature = "postgres-tls")]
    TlsConfiguration(&'static str),
    /// An encoded parameter has a different OID from the explicit declaration.
    ParameterType {
        parameter: usize,
        expected: ParamType,
        actual: ParamType,
    },
    /// PostgreSQL rejected an operation.
    Server {
        /// The five-character SQLSTATE, when supplied by the server.
        sqlstate: Option<[u8; 5]>,
        /// The constraint name, when supplied by the server.
        constraint: Option<Box<str>>,
    },
}

impl PostgresError {
    /// Return the five-character SQLSTATE supplied by PostgreSQL.
    pub fn sqlstate(&self) -> Option<&str> {
        match self {
            Self::Server { sqlstate, .. } => std::str::from_utf8(sqlstate.as_ref()?).ok(),
            _ => None,
        }
    }

    /// Return the constraint name supplied by PostgreSQL.
    pub fn constraint(&self) -> Option<&str> {
        match self {
            Self::Server { constraint, .. } => constraint.as_deref(),
            _ => None,
        }
    }
}

impl fmt::Display for PostgresError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Authentication(message) => {
                write!(out, "PostgreSQL authentication failed: {message}")
            }
            #[cfg(feature = "postgres-async")]
            Self::TransactionAlreadyOpen => {
                out.write_str("a PostgreSQL transaction is already open")
            }
            #[cfg(feature = "postgres-async")]
            Self::TransactionNotActive => out.write_str("the PostgreSQL transaction has ended"),
            #[cfg(feature = "postgres-async")]
            Self::TransactionRolledBack => {
                out.write_str("the PostgreSQL transaction was rolled back")
            }
            #[cfg(feature = "postgres-async")]
            Self::CommitOutcomeUnknown(error) => {
                write!(out, "PostgreSQL commit outcome is unknown: {error}")
            }
            #[cfg(feature = "postgres-tls")]
            Self::Tls(error) => write!(out, "PostgreSQL TLS failed: {error}"),
            #[cfg(feature = "postgres-tls")]
            Self::TlsConfiguration(message) => {
                write!(out, "invalid PostgreSQL TLS configuration: {message}")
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
            Self::Server { .. } => match self.sqlstate() {
                Some(code) => write!(out, "PostgreSQL error {code}"),
                None => out.write_str("PostgreSQL error"),
            },
        }
    }
}

impl std::error::Error for PostgresError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            #[cfg(feature = "postgres-async")]
            Self::CommitOutcomeUnknown(error) => Some(error.as_ref()),
            #[cfg(feature = "postgres-tls")]
            Self::Tls(error) => Some(error),
            _ => None,
        }
    }
}

impl From<PostgresError> for Error {
    fn from(error: PostgresError) -> Self {
        Self::Postgres(error)
    }
}
