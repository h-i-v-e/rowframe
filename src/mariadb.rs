//! Apply declarative changes to the selected MariaDB database.
//!
//! Use [`migrate`] for native MariaDB or PostgreSQL DDL. Use [`migrate_schema`]
//! with [`MigrationOptions`] to reuse a [`Schema`] across adapters.
//! The connection must be idle with autocommit enabled.
//!
//! ## Recovery after a failure
//!
//! MariaDB commits DDL statement by statement. A failure can leave an
//! already-applied prefix. [`Error::MariaDbPartialMigration`] reports how many
//! statements the server acknowledged and preserves the cause. Inspect the
//! live schema before retrying, especially after losing the connection.
//!
//! ```no_run
//! use schema_conform::{Error, mariadb::{migrate, SourceDialect}};
//!
//! # fn apply(db: &mut mysql::Conn) -> Result<(), Error> {
//! let ddl = "CREATE TABLE account (id BIGINT PRIMARY KEY)";
//! match migrate(db, ddl, SourceDialect::MariaDb, false) {
//!     Ok(report) => println!("Applied {} statements", report.applied_statements),
//!     Err(error @ Error::MariaDbPartialMigration { .. }) => {
//!         eprintln!("Inspect the partially migrated database");
//!         return Err(error);
//!     }
//!     Err(error) => return Err(error),
//! }
//! # Ok(())
//! # }
//! ```

use std::collections::{BTreeSet, btree_map::Entry};

use mysql::{Conn, Row, prelude::Queryable};

use crate::{Dialect, Error, MariaDbOptions, MigrationOptions, MigrationReport, Schema, model};

mod catalog;
pub(crate) mod native;
mod planner;
mod programs;
mod session;
mod sql;

use native::programs::Program;

/// SQL dialect in the desired schema file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceDialect {
    /// PostgreSQL DDL, translated to MariaDB.
    Postgres,
    /// MariaDB DDL.
    MariaDb,
}

impl From<SourceDialect> for Dialect {
    fn from(source: SourceDialect) -> Self {
        match source {
            SourceDialect::Postgres => Self::Postgres,
            SourceDialect::MariaDb => Self::MariaDb,
        }
    }
}

/// Bring the connection's selected MariaDB database into line with `schema_sql`.
/// Native MariaDB declarations can include stored routines and triggers.
///
/// Use an idle, autocommit connection to MariaDB 10.11 or newer. Set
/// `allow_drops` to remove omitted columns and to remove omitted tables when
/// a PostgreSQL `CREATE SCHEMA public` or an explicit selected database
/// declaration marks the whole database as managed.
///
/// MariaDB commits DDL individually. If a migration fails, successful earlier
/// statements stay applied. The error reports their acknowledged count.
///
/// # Errors
/// Returns an error for unsupported SQL or session settings, a conflicting
/// dependency, a migration lock timeout, or a MariaDB operation failure.
pub fn migrate(
    connection: &mut Conn,
    schema_sql: &str,
    source_dialect: SourceDialect,
    allow_drops: bool,
) -> Result<MigrationReport, Error> {
    let session = session::Session::inspect(connection)?;
    let (desired, programs) = match source_dialect {
        SourceDialect::Postgres => {
            let source = crate::postgres::parser::parse(schema_sql)?;
            let mut desired =
                sql::project_postgres(source, &session.database, &MariaDbOptions::default())?;
            if session.case_insensitive {
                fold_table_names(&mut desired)?;
            }
            (desired, Vec::new())
        }
        SourceDialect::MariaDb => {
            let (mut desired, programs) =
                native::parse(schema_sql, &session.database, session.case_insensitive)?;
            sql::validate_schema(&mut desired, &session.database)?;
            (desired, programs)
        }
    };

    migrate_prepared(connection, &session, &desired, &programs, allow_drops)
}

/// Parse and apply a schema written in any supported source dialect.
///
/// The source dialect selects the parser. To apply one declaration to several
/// targets, use [`Schema::parse`] once and call [`migrate_schema`] for each.
///
/// # Errors
///
/// Returns an error for unsupported definitions, unsuitable session settings, or driver errors. Inspect [`Error::MariaDbPartialMigration`] for acknowledged changes.
pub fn migrate_with_options(
    connection: &mut Conn,
    schema_sql: &str,
    source_dialect: impl Into<Dialect>,
    options: &MigrationOptions,
) -> Result<MigrationReport, Error> {
    migrate_schema(
        connection,
        &Schema::parse(schema_sql, source_dialect.into())?,
        options,
    )
}

/// Apply a previously parsed schema to the selected MariaDB database.
///
/// Use the options supplied to [`Schema::validate_for`]. The adapter checks the
/// live catalog and applies the required operations on the supplied connection.
///
/// # Errors
///
/// Returns an error for unsupported definitions, unsuitable session settings, or driver errors. Inspect [`Error::MariaDbPartialMigration`] for acknowledged changes.
pub fn migrate_schema(
    connection: &mut Conn,
    schema: &Schema,
    options: &MigrationOptions,
) -> Result<MigrationReport, Error> {
    let session = session::Session::inspect(connection)?;
    let (desired, programs) = prepare_schema(
        schema,
        &session.database,
        session.case_insensitive,
        &options.mariadb,
    )?;
    migrate_prepared(
        connection,
        &session,
        &desired,
        programs,
        options.allow_drops,
    )
}

pub(crate) fn prepare_schema<'a>(
    schema: &'a Schema,
    database: &str,
    case_insensitive: bool,
    options: &MariaDbOptions,
) -> Result<(model::Schema, &'a [Program]), Error> {
    if let Some((native, programs)) = schema.native_mariadb() {
        let mut desired = native.clone();
        native::retarget_database(&mut desired, database);
        if case_insensitive {
            fold_table_names(&mut desired)?;
        }
        sql::validate_schema(&mut desired, database)?;
        return Ok((desired, programs));
    }
    let mut desired = sql::project_postgres(schema.postgres_model()?, database, options)?;
    if case_insensitive {
        fold_table_names(&mut desired)?;
    }
    Ok((desired, &[]))
}

fn migrate_prepared(
    connection: &mut Conn,
    session: &session::Session,
    desired: &model::Schema,
    programs: &[Program],
    allow_drops: bool,
) -> Result<MigrationReport, Error> {
    session.with_lock(connection, |connection| {
        apply(connection, session, desired, programs, allow_drops)
    })
}

fn apply(
    connection: &mut Conn,
    session: &session::Session,
    desired: &model::Schema,
    programs: &[Program],
    allow_drops: bool,
) -> Result<MigrationReport, Error> {
    let inspect = |connection: &mut Conn| {
        catalog::inspect(
            connection,
            &session.database,
            desired,
            allow_drops,
            session.case_insensitive,
        )
    };
    let live = inspect(connection)?;
    let plan = planner::plan(desired, &live, allow_drops)?;
    if !plan.statements.is_empty() {
        reject_temporary_shadows(connection, desired, &live.schema, allow_drops)?;
    }
    for (completed, statement) in plan.statements.iter().enumerate() {
        connection
            .query_drop(statement)
            .map_err(|source| with_progress(database_error(statement, source), completed))?;
    }

    let mut applied_statements = plan.statements.len();
    if applied_statements != 0 {
        let live = inspect(connection).map_err(|error| with_progress(error, applied_statements))?;
        let remaining = planner::plan(desired, &live, allow_drops)
            .map_err(|error| with_progress(error, applied_statements))?;
        if let Some(statement) = remaining.statements.first() {
            return Err(with_progress(
                Error::Unsupported(format!(
                    "MariaDB schema did not converge; next operation would be {statement}"
                )),
                applied_statements,
            ));
        }
    }
    if !programs.is_empty() {
        applied_statements =
            session::with_program_mode(connection, applied_statements, |connection| {
                programs::apply(connection, session, programs, applied_statements)
            })?;
    }
    Ok(MigrationReport {
        applied_statements,
        skipped_drops: plan.skipped_drops,
    })
}

fn reject_temporary_shadows(
    connection: &mut Conn,
    desired: &model::Schema,
    live: &model::Schema,
    allow_drops: bool,
) -> Result<(), Error> {
    use crate::model::ConstraintKind::ForeignKey;

    let mut names = desired.tables.keys().collect::<BTreeSet<_>>();
    for table in desired.tables.values() {
        for constraint in &table.constraints {
            if let ForeignKey {
                referenced_table, ..
            } = &constraint.kind
            {
                names.insert(referenced_table);
            }
        }
    }
    if allow_drops && !desired.schemas.is_empty() {
        names.extend(live.tables.keys());
    }

    for name in names {
        let query = format!("SHOW CREATE TABLE {}", sql::qualified(name));
        match connection.query_first::<Row, _>(&query) {
            Ok(Some(row)) => {
                let definition = row.get::<String, _>(1).ok_or_else(|| {
                    Error::Unsupported(format!(
                        "MariaDB did not return a definition for {}",
                        sql::qualified(name)
                    ))
                })?;
                if definition.starts_with("CREATE TEMPORARY TABLE ") {
                    return Err(Error::Unsupported(format!(
                        "temporary table shadows MariaDB table {}",
                        sql::qualified(name)
                    )));
                }
            }
            Ok(None) => {
                return Err(Error::Unsupported(format!(
                    "MariaDB did not return a definition for {}",
                    sql::qualified(name)
                )));
            }
            Err(mysql::Error::MySqlError(error)) if error.code == 1146 => {}
            Err(source) => return Err(database_error(&query, source)),
        }
    }
    Ok(())
}

fn fold_table_names(desired: &mut model::Schema) -> Result<(), Error> {
    use crate::model::ConstraintKind::ForeignKey;

    for (mut name, mut table) in std::mem::take(&mut desired.tables) {
        name.name = name.name.to_lowercase();
        for constraint in &mut table.constraints {
            if let ForeignKey {
                referenced_table, ..
            } = &mut constraint.kind
            {
                referenced_table.name = referenced_table.name.to_lowercase();
            }
        }
        match desired.tables.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(table);
            }
            Entry::Occupied(entry) => {
                return Err(Error::InvalidSchema(format!(
                    "duplicate MariaDB table {}",
                    sql::qualified(entry.key())
                )));
            }
        }
    }
    Ok(())
}

fn with_progress(source: Error, applied_statements: usize) -> Error {
    if applied_statements == 0 {
        source
    } else {
        Error::MariaDbPartialMigration {
            applied_statements,
            source: Box::new(source),
        }
    }
}

fn database_error(operation: &str, source: mysql::Error) -> Error {
    Error::MariaDbDatabase {
        operation: operation.to_owned(),
        source,
    }
}
