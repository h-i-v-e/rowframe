#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

#[cfg(feature = "mariadb")]
pub mod mariadb;
mod model;
mod options;
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
pub mod postgres;
// Keep the shared PostgreSQL DDL parser available without the database driver.
#[cfg(not(any(feature = "postgres", feature = "postgres-offline")))]
mod postgres;
#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline", feature = "sqlite")
))]
mod query;
pub mod schema;
#[cfg(feature = "sqlite")]
pub mod sqlite;

pub use options::*;
#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]
pub use query::{DescribedColumn, QueryDescription, RowBound};
#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline", feature = "sqlite")
))]
pub use query::{
    QueryFunctionSignature, QuerySpan, QueryTypeError, QueryTypeOptions, ResultColumn,
};
pub use schema::{Dialect, Schema, Target};

/// The outcome of a successful migration, including any disabled drops.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct MigrationReport {
    /// Number of DDL statements executed and committed.
    pub applied_statements: usize,
    /// Tables and columns omitted from the desired schema when drops were disabled.
    pub skipped_drops: Vec<SkippedDrop>,
}

/// A table or column that the desired schema omits.
#[derive(Debug, Eq, PartialEq)]
pub enum SkippedDrop {
    /// A table in a fully managed schema.
    Table { schema: String, table: String },
    /// A column in a declared table.
    Column {
        schema: String,
        table: String,
        column: String,
    },
}

/// A schema definition, planning, or database error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The desired schema is inconsistent or could not be parsed.
    #[error("invalid schema: {0}")]
    InvalidSchema(String),
    /// A definition or change is outside this adapter's supported subset.
    #[error("unsupported schema or migration: {0}")]
    Unsupported(String),
    /// The operation requires a database adapter disabled at compile time.
    #[error("enable the {feature} Cargo feature to use this database adapter")]
    FeatureDisabled { feature: &'static str },
    /// A desired schema could not be represented on a requested target.
    #[error("{target} schema validation failed: {source}")]
    TargetValidation {
        target: String,
        #[source]
        source: Box<Error>,
    },
    /// The caller must finish its transaction before a PostgreSQL operation that owns one.
    #[error("operation requires an idle PostgreSQL connection")]
    ActiveTransaction,
    /// Finish the caller's transaction before starting a SQLite migration.
    #[error("migration requires an idle SQLite connection")]
    SqliteActiveTransaction,
    /// Finish the caller's transaction and enable autocommit before migrating MariaDB.
    #[error("migration requires an idle MariaDB connection in autocommit mode")]
    MariaDbActiveTransaction,
    /// The live catalog changed while the migration acquired table locks.
    #[error("PostgreSQL schema changed while acquiring migration table locks")]
    ConcurrentSchemaChange,
    /// The caller's PostgreSQL migration policy rejected the locked plan.
    #[cfg(feature = "postgres")]
    #[error("PostgreSQL migration plan rejected: {0}")]
    MigrationPlanRejected(String),
    /// An exception manifest or statement is invalid.
    #[cfg(feature = "postgres-exceptions")]
    #[error("invalid PostgreSQL migration exception {version}: {reason}")]
    InvalidMigrationException { version: i64, reason: String },
    /// An exception's check did not prove that it had completed.
    #[cfg(feature = "postgres-exceptions")]
    #[error("PostgreSQL migration exception {version} check failed: {reason}")]
    MigrationExceptionCheckFailed { version: i64, reason: String },
    /// An exception ledger or its recorded history is invalid for this deployment.
    #[cfg(feature = "postgres-exceptions")]
    #[error("invalid PostgreSQL exception ledger: {0}")]
    InvalidExceptionLedger(String),
    /// PostgreSQL rejected an operation or the connection failed.
    #[cfg(feature = "postgres")]
    #[error("{operation}: {}", postgres_error_message(.source))]
    Database {
        operation: String,
        #[source]
        source: ::postgres::Error,
    },
    /// SQLite rejected an operation or the connection failed.
    #[cfg(feature = "sqlite")]
    #[error("{operation}: {source}")]
    SqliteDatabase {
        operation: String,
        #[source]
        source: rusqlite::Error,
    },
    /// MariaDB rejected an operation or the connection failed.
    #[cfg(feature = "mariadb")]
    #[error("{operation}: {source}")]
    MariaDbDatabase {
        operation: String,
        #[source]
        source: mysql::Error,
    },
    /// Migration failed after MariaDB acknowledged one or more DDL statements.
    #[error(
        "MariaDB migration stopped after {applied_statements} committed DDL statements: {source}"
    )]
    MariaDbPartialMigration {
        applied_statements: usize,
        #[source]
        source: Box<Error>,
    },
}

#[cfg(feature = "postgres")]
fn postgres_error_message(error: &::postgres::Error) -> String {
    match error.as_db_error() {
        Some(database) => format!("{} ({})", database.message(), database.code().code()),
        None => error.to_string(),
    }
}

#[cfg(feature = "postgres")]
impl From<::postgres::Error> for Error {
    fn from(source: ::postgres::Error) -> Self {
        Self::Database {
            operation: "read PostgreSQL catalog".into(),
            source,
        }
    }
}
