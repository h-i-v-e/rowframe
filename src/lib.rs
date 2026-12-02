#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

pub mod mariadb;
mod model;
mod options;
pub mod postgres;
pub mod schema;
pub mod sqlite;

pub use options::*;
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
    /// A desired schema could not be represented on a requested target.
    #[error("{target} schema validation failed: {source}")]
    TargetValidation {
        target: String,
        #[source]
        source: Box<Error>,
    },
    /// The caller must finish its transaction before starting a migration.
    #[error("migration requires an idle PostgreSQL connection")]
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
    /// PostgreSQL rejected an operation or the connection failed.
    #[error("{operation}: {}", postgres_error_message(.source))]
    Database {
        operation: String,
        #[source]
        source: ::postgres::Error,
    },
    /// SQLite rejected an operation or the connection failed.
    #[error("{operation}: {source}")]
    SqliteDatabase {
        operation: String,
        #[source]
        source: rusqlite::Error,
    },
    /// MariaDB rejected an operation or the connection failed.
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

fn postgres_error_message(error: &::postgres::Error) -> String {
    match error.as_db_error() {
        Some(database) => format!("{} ({})", database.message(), database.code().code()),
        None => error.to_string(),
    }
}

impl From<::postgres::Error> for Error {
    fn from(source: ::postgres::Error) -> Self {
        Self::Database {
            operation: "read PostgreSQL catalog".into(),
            source,
        }
    }
}
