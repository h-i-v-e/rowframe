//! Reconcile SQLite’s `main` database and infer SQLite result columns.
//!
//! [`migrate`] accepts native DDL or a PostgreSQL declaration. For a shared
//! [`Schema`], call [`migrate_schema`] with the desired [`SqliteOptions`]
//! in [`MigrationOptions`]. The adapter may rebuild a table to represent a
//! change. It checks foreign keys before committing the migration.
//!
//! ```
//! use schema_conform::sqlite::{migrate, SourceDialect};
//!
//! let mut db = rusqlite::Connection::open_in_memory()?;
//! let ddl = "CREATE TABLE account (id INTEGER PRIMARY KEY, email TEXT)";
//! let first = migrate(&mut db, ddl, SourceDialect::Sqlite, false)?;
//! assert!(first.applied_statements > 0);
//! let again = migrate(&mut db, ddl, SourceDialect::Sqlite, false)?;
//! assert_eq!(again.applied_statements, 0);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! With `query-analysis`, pass the migration's storage options to
//! `infer_columns` so translated UUID, date and numeric columns use the
//! same representations in the query description and the database.

use rusqlite::{Connection, TransactionBehavior, config::DbConfig};

use crate::{Dialect, Error, MigrationOptions, MigrationReport, Schema, SqliteOptions};
#[cfg(feature = "query-analysis")]
use crate::{QueryTypeError, QueryTypeOptions, ResultColumn, query};

mod foreign_keys;
pub(crate) mod native;
mod reconcile;
mod sql;
mod storage;

/// Infer a SQLite statement's result column names and types in output order.
///
/// For translated schemas, use the same storage choices as the migration.
/// A computed result expression requires an alias. Expressions with varying
/// SQLite storage classes require a cast or produce a type inference error.
#[cfg(feature = "query-analysis")]
pub fn infer_columns(
    schema: &Schema,
    sql: &str,
    storage: &SqliteOptions,
) -> Result<Vec<ResultColumn>, QueryTypeError> {
    infer_columns_with_options(schema, sql, storage, &QueryTypeOptions::default())
}

/// Infer SQLite result columns with the caller's placeholder type hints.
#[cfg(feature = "query-analysis")]
pub fn infer_columns_with_options(
    schema: &Schema,
    sql: &str,
    storage: &SqliteOptions,
    options: &QueryTypeOptions,
) -> Result<Vec<ResultColumn>, QueryTypeError> {
    query::infer_sqlite(schema, sql, storage, options)
}

/// SQL dialect used by the desired schema file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceDialect {
    /// PostgreSQL DDL, translated to SQLite.
    Postgres,
    /// SQLite DDL.
    Sqlite,
}

impl From<SourceDialect> for Dialect {
    fn from(source: SourceDialect) -> Self {
        match source {
            SourceDialect::Postgres => Self::Postgres,
            SourceDialect::Sqlite => Self::Sqlite,
        }
    }
}

/// Reconcile tables and declared native triggers in SQLite's `main` database.
///
/// The migration owns a transaction on the supplied idle connection. Set
/// `allow_drops` to remove omitted columns from declared tables. When a
/// PostgreSQL source explicitly declares `CREATE SCHEMA public` (or `main`),
/// this flag also permits removing omitted tables in SQLite's `main` database.
///
/// # Errors
///
/// Returns an error for invalid or unsupported DDL or changes, an active
/// caller transaction, a foreign key violation, or a SQLite operation failure.
pub fn migrate(
    connection: &mut Connection,
    schema_sql: &str,
    source_dialect: SourceDialect,
    allow_drops: bool,
) -> Result<MigrationReport, Error> {
    migrate_prepared(connection, allow_drops, || {
        let mut desired = validation_database()?;
        let managed = match source_dialect {
            SourceDialect::Postgres => {
                let schema = crate::postgres::parser::parse(schema_sql)?;
                load_definitions(
                    &desired,
                    &sql::convert_postgres(&schema, &SqliteOptions::default())?,
                )?;
                !schema.schemas.is_empty()
            }
            SourceDialect::Sqlite => {
                native::load(&mut desired, schema_sql)?;
                false
            }
        };
        Ok((desired, managed))
    })
}

/// Parse and apply a desired schema using the supplied SQLite storage and migration options.
///
/// The source dialect selects the parser. To apply one declaration to several
/// targets, use [`Schema::parse`] once and call [`migrate_schema`] for each.
///
/// # Errors
///
/// Returns an error for an active transaction, unrepresentable definitions, foreign key violations, or driver errors.
pub fn migrate_with_options(
    connection: &mut Connection,
    schema_sql: &str,
    source_dialect: impl Into<Dialect>,
    options: &MigrationOptions,
) -> Result<MigrationReport, Error> {
    let schema = Schema::parse(schema_sql, source_dialect.into())?;
    migrate_schema(connection, &schema, options)
}

/// Apply a previously parsed schema to SQLite's `main` database.
///
/// Use the options supplied to [`Schema::validate_for`]. The adapter checks the
/// live catalog and applies the required operations on the supplied connection.
///
/// # Errors
///
/// Returns an error for an active transaction, unrepresentable definitions, foreign key violations, or driver errors.
pub fn migrate_schema(
    connection: &mut Connection,
    schema: &Schema,
    options: &MigrationOptions,
) -> Result<MigrationReport, Error> {
    migrate_prepared(connection, options.allow_drops, || {
        prepare_schema(schema, &options.sqlite)
    })
}

fn migrate_prepared(
    connection: &mut Connection,
    allow_drops: bool,
    prepare: impl FnOnce() -> Result<(Connection, bool), Error>,
) -> Result<MigrationReport, Error> {
    if !connection.is_autocommit() {
        return Err(Error::SqliteActiveTransaction);
    }

    let (desired, manage_tables) = prepare()?;
    let settings = ConnectionSettings::read(connection)?;
    let result = settings
        .prepare(connection)
        .and_then(|()| apply(connection, &desired, allow_drops, manage_tables));
    let restored = settings.restore(connection);
    result.and_then(|report| restored.map(|()| report))
}

pub(crate) fn prepare_schema(
    schema: &Schema,
    options: &SqliteOptions,
) -> Result<(Connection, bool), Error> {
    let desired = validation_database()?;
    if let Some(definitions) = schema.native_sqlite() {
        load_definitions(&desired, definitions)?;
        return Ok((desired, false));
    }
    let parsed = schema.postgres_model()?;
    load_definitions(&desired, &sql::convert_postgres(&parsed, options)?)?;
    Ok((desired, !parsed.schemas.is_empty()))
}

fn validation_database() -> Result<Connection, Error> {
    let desired = Connection::open_in_memory()
        .map_err(|source| database_error("open SQLite schema validation database", source))?;
    desired
        .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)
        .map_err(|source| database_error("configure SQLite schema validation database", source))?;
    Ok(desired)
}

fn load_definitions(desired: &Connection, definitions: &[String]) -> Result<(), Error> {
    definitions.iter().try_for_each(|statement| {
        desired
            .execute_batch(statement)
            .map_err(|source| database_error(statement, source))
    })
}

fn apply(
    connection: &mut Connection,
    desired: &Connection,
    allow_drops: bool,
    manage_tables: bool,
) -> Result<MigrationReport, Error> {
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|source| database_error("begin SQLite migration", source))?;
    let plan = reconcile::plan(desired, &tx, allow_drops, manage_tables)?;
    for statement in &plan.statements {
        tx.execute_batch(statement)
            .map_err(|source| database_error(statement, source))?;
    }
    foreign_keys::verify(&tx, &plan.changed_tables, &plan.dropped_tables)?;
    if !plan.statements.is_empty() {
        let remaining = reconcile::plan(desired, &tx, allow_drops, manage_tables)?;
        if let Some(statement) = remaining.statements.first() {
            return Err(Error::Unsupported(format!(
                "SQLite schema did not converge; next operation would be {statement}"
            )));
        }
    }

    tx.commit()
        .map_err(|source| database_error("commit SQLite migration", source))?;
    Ok(MigrationReport {
        applied_statements: plan.applied_statements,
        skipped_drops: plan.skipped_drops,
    })
}

struct ConnectionSettings {
    foreign_keys: bool,
    legacy_alter_table: bool,
    defer_foreign_keys: bool,
    ignore_check_constraints: bool,
}

impl ConnectionSettings {
    fn read(connection: &Connection) -> Result<Self, Error> {
        let read = |option| {
            connection
                .db_config(option)
                .map_err(|source| database_error("read SQLite connection settings", source))
        };
        let read_pragma = |name| {
            connection
                .pragma_query_value(None, name, |row| row.get(0))
                .map_err(|source| database_error(name, source))
        };
        Ok(Self {
            foreign_keys: read(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY)?,
            legacy_alter_table: read(DbConfig::SQLITE_DBCONFIG_LEGACY_ALTER_TABLE)?,
            defer_foreign_keys: read_pragma("defer_foreign_keys")?,
            ignore_check_constraints: read_pragma("ignore_check_constraints")?,
        })
    }

    fn prepare(&self, connection: &Connection) -> Result<(), Error> {
        // Dropping a rebuilt table must not run foreign key actions. Legacy
        // rename allows dependent schemas to refer to the original table name
        // during the swap. Both settings are restored after the transaction.
        if self.foreign_keys {
            configure(connection, DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
        }
        if !self.legacy_alter_table {
            configure(
                connection,
                DbConfig::SQLITE_DBCONFIG_LEGACY_ALTER_TABLE,
                true,
            )?;
        }
        if self.ignore_check_constraints {
            set_pragma(connection, "ignore_check_constraints", false)?;
        }
        Ok(())
    }

    fn restore(&self, connection: &Connection) -> Result<(), Error> {
        let legacy = configure(
            connection,
            DbConfig::SQLITE_DBCONFIG_LEGACY_ALTER_TABLE,
            self.legacy_alter_table,
        );
        let foreign_keys = configure(
            connection,
            DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY,
            self.foreign_keys,
        );
        let mut status = legacy.and(foreign_keys);
        for (name, enabled) in [
            ("defer_foreign_keys", self.defer_foreign_keys),
            ("ignore_check_constraints", self.ignore_check_constraints),
        ] {
            if enabled {
                status = status.and(set_pragma(connection, name, true));
            }
        }
        status
    }
}

fn configure(connection: &Connection, option: DbConfig, value: bool) -> Result<(), Error> {
    connection
        .set_db_config(option, value)
        .map(|_| ())
        .map_err(|source| database_error("configure SQLite migration connection", source))
}

fn set_pragma(connection: &Connection, name: &str, value: bool) -> Result<(), Error> {
    connection
        .pragma_update(None, name, value)
        .map_err(|source| database_error(name, source))
}

fn database_error(operation: &str, source: rusqlite::Error) -> Error {
    Error::SqliteDatabase {
        operation: operation.to_owned(),
        source,
    }
}
