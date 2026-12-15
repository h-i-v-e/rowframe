use std::fmt;

use super::ParamType;
use crate::Error;

/// An error specific to a PostgreSQL connection or server.
///
/// Use [`crate::Error::as_postgres`] to inspect an error without parsing
/// its message. For example, a uniqueness conflict can identify the exact
/// constraint. Treat [`Self::CommitOutcomeUnknown`] separately. Verify the
/// outcome of the original operation before considering a retry.
///
/// ```
/// use rowframe::Error;
///
/// fn is_duplicate_email(error: &Error) -> bool {
///     error.as_postgres().is_some_and(|pg| {
///         pg.is_unique_violation() && pg.constraint() == Some("account_email_key")
///     })
/// }
/// ```
#[derive(Debug)]
#[non_exhaustive]
pub enum PostgresError {
    /// Authentication failed.
    Authentication(&'static str),
    /// The session already has an open or failed transaction.
    TransactionAlreadyOpen,
    /// The guarded transaction has already ended.
    TransactionNotActive,
    /// PostgreSQL rolled the transaction back instead of committing it.
    TransactionRolledBack,
    /// The connection failed before the result of `COMMIT` could be confirmed.
    CommitOutcomeUnknown(Box<Error>),
    /// TLS connection or certificate validation failed.
    #[cfg(feature = "postgres-tls")]
    Tls(rustls::Error),
    /// The supplied TLS trust configuration was invalid.
    #[cfg(feature = "postgres-tls")]
    TlsConfiguration(&'static str),
    /// An encoded parameter has a different OID from the explicit declaration.
    ParameterType {
        /// Zero-based position in the parameter slice.
        parameter: usize,
        /// Type declared for the statement slot.
        expected: ParamType,
        /// Type selected by the value’s encoder.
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

    /// Return whether PostgreSQL reported a unique constraint violation (`23505`).
    pub fn is_unique_violation(&self) -> bool {
        self.has_sqlstate(b"23505")
    }

    /// Return whether PostgreSQL reported a foreign key violation (`23503`).
    pub fn is_foreign_key_violation(&self) -> bool {
        self.has_sqlstate(b"23503")
    }

    /// Return whether PostgreSQL reported a check constraint violation (`23514`).
    pub fn is_check_violation(&self) -> bool {
        self.has_sqlstate(b"23514")
    }

    /// Return whether PostgreSQL reported a not-null constraint violation (`23502`).
    pub fn is_not_null_violation(&self) -> bool {
        self.has_sqlstate(b"23502")
    }

    /// Return whether PostgreSQL reported a serialization failure (`40001`).
    pub fn is_serialization_failure(&self) -> bool {
        self.has_sqlstate(b"40001")
    }

    /// Return whether PostgreSQL reported a deadlock (`40P01`).
    pub fn is_deadlock(&self) -> bool {
        self.has_sqlstate(b"40P01")
    }

    fn has_sqlstate(&self, code: &[u8; 5]) -> bool {
        matches!(self, Self::Server { sqlstate: Some(sqlstate), .. } if sqlstate == code)
    }
}

impl fmt::Display for PostgresError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Authentication(message) => {
                write!(out, "PostgreSQL authentication failed: {message}")
            }
            Self::TransactionAlreadyOpen => {
                out.write_str("a PostgreSQL transaction is already open")
            }
            Self::TransactionNotActive => out.write_str("the PostgreSQL transaction has ended"),
            Self::TransactionRolledBack => {
                out.write_str("the PostgreSQL transaction was rolled back")
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_exact_server_sqlstates() {
        type Classifier = fn(&PostgresError) -> bool;
        let classifiers: [(&[u8; 5], Classifier); 6] = [
            (b"23505", PostgresError::is_unique_violation),
            (b"23503", PostgresError::is_foreign_key_violation),
            (b"23514", PostgresError::is_check_violation),
            (b"23502", PostgresError::is_not_null_violation),
            (b"40001", PostgresError::is_serialization_failure),
            (b"40P01", PostgresError::is_deadlock),
        ];
        let sqlstates = classifiers.iter().map(|(code, _)| Some(*code)).chain([
            None,
            Some(b"23000"),
            Some(b"40003"),
        ]);

        for sqlstate in sqlstates {
            let error = Error::from(PostgresError::Server {
                sqlstate: sqlstate.copied(),
                constraint: None,
            });
            let error = error.as_postgres().unwrap();
            for (code, classifies) in classifiers {
                assert_eq!(classifies(error), sqlstate == Some(code));
            }
        }
        assert!(
            classifiers
                .iter()
                .all(|(_, classifies)| { !classifies(&PostgresError::TransactionRolledBack) })
        );
        assert!(Error::NoRows.as_postgres().is_none());
    }
}
