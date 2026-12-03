use mysql::{Conn, prelude::Queryable};

use crate::{Error, MigrationReport};

use super::{database_error, with_progress};

const SQL_MODE: &str = concat!(
    "STRICT_ALL_TABLES,NO_BACKSLASH_ESCAPES,NO_ENGINE_SUBSTITUTION,",
    "NO_AUTO_VALUE_ON_ZERO,NO_ZERO_IN_DATE,NO_ZERO_DATE"
);

const PROGRAM_SQL_MODE: &str = concat!(
    "STRICT_ALL_TABLES,NO_ENGINE_SUBSTITUTION,",
    "NO_AUTO_VALUE_ON_ZERO,NO_ZERO_IN_DATE,NO_ZERO_DATE"
);

pub(super) struct Session {
    pub database: String,
    pub case_insensitive: bool,
    sql_mode: String,
}

pub(super) fn with_program_mode(
    connection: &mut Conn,
    completed: usize,
    apply: impl FnOnce(&mut Conn) -> Result<usize, Error>,
) -> Result<usize, Error> {
    set_sql_mode(connection, PROGRAM_SQL_MODE).map_err(|error| with_progress(error, completed))?;
    let result = apply(connection);
    let restored = set_sql_mode(connection, SQL_MODE);
    result.and_then(|count| {
        restored.map_err(|error| with_progress(error, count))?;
        Ok(count)
    })
}

impl Session {
    pub fn inspect(connection: &mut Conn) -> Result<Self, Error> {
        let read_error = |source| database_error("read MariaDB session settings", source);
        let (database, version): (Option<String>, String) = connection
            .query_first("SELECT DATABASE(), VERSION()")
            .map_err(read_error)?
            .ok_or_else(missing_settings)?;
        if !is_supported_version(&version) {
            return Err(Error::Unsupported(format!(
                "MariaDB 10.11 or newer is required, server reports {version}"
            )));
        }
        let database = database.ok_or_else(|| {
            Error::InvalidSchema("select a MariaDB database before migrating".into())
        })?;
        if matches!(
            database.to_ascii_lowercase().as_str(),
            "information_schema" | "performance_schema" | "mysql" | "sys"
        ) {
            return Err(Error::Unsupported(format!(
                "MariaDB system database {database} cannot be managed"
            )));
        }
        let (in_tx, autocommit, foreign_keys, checks, unique, explicit_defaults, case_mode, sql_mode): (
            bool,
            bool,
            bool,
            bool,
            bool,
            bool,
            u8,
            String,
        ) = connection
            .query_first(
                "SELECT @@in_transaction, @@autocommit, @@foreign_key_checks, \
                        @@check_constraint_checks, @@unique_checks, @@explicit_defaults_for_timestamp, \
                        @@lower_case_table_names, @@session.sql_mode",
            )
            .map_err(read_error)?
            .ok_or_else(missing_settings)?;
        if in_tx || !autocommit {
            return Err(Error::MariaDbActiveTransaction);
        }
        if !foreign_keys || !checks || !unique || !explicit_defaults {
            return Err(Error::Unsupported(
                "MariaDB migrations require foreign_key_checks, check_constraint_checks, unique_checks, and explicit_defaults_for_timestamp".into(),
            ));
        }
        Ok(Self {
            database,
            case_insensitive: case_mode != 0,
            sql_mode,
        })
    }

    pub fn with_lock(
        &self,
        connection: &mut Conn,
        apply: impl FnOnce(&mut Conn) -> Result<MigrationReport, Error>,
    ) -> Result<MigrationReport, Error> {
        acquire_lock(connection)?;
        let changed_mode = self.sql_mode != SQL_MODE;
        let prepared = if changed_mode {
            set_sql_mode(connection, SQL_MODE)
        } else {
            Ok(())
        };
        let result = prepared.and_then(|()| apply(connection));
        let restored = if changed_mode {
            set_sql_mode(connection, &self.sql_mode)
        } else {
            Ok(())
        };
        let released = release_lock(connection);
        result.and_then(|report| {
            restored
                .and(released)
                .map_err(|error| with_progress(error, report.applied_statements))?;
            Ok(report)
        })
    }
}

fn is_supported_version(version: &str) -> bool {
    if !version.to_ascii_lowercase().contains("mariadb") {
        return false;
    }
    let version = version.strip_prefix("5.5.5-").unwrap_or(version);
    let mut parts = version.split('.').map(str::parse::<u16>);
    matches!((parts.next(), parts.next()), (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= (10, 11))
}

fn acquire_lock(connection: &mut Conn) -> Result<(), Error> {
    let acquired = connection
        .query_first::<Option<u8>, _>(
            "SELECT GET_LOCK(CONCAT('schema_conform:', SHA1(LOWER(DATABASE()))), 10)",
        )
        .map_err(|source| database_error("acquire MariaDB migration lock", source))?;
    if acquired.flatten() != Some(1) {
        return Err(Error::Unsupported(
            "could not acquire the MariaDB migration lock".into(),
        ));
    }
    Ok(())
}

fn release_lock(connection: &mut Conn) -> Result<(), Error> {
    let released = connection
        .query_first::<Option<u8>, _>(
            "SELECT RELEASE_LOCK(CONCAT('schema_conform:', SHA1(LOWER(DATABASE()))))",
        )
        .map_err(|source| database_error("release MariaDB migration lock", source))?;
    if released.flatten() != Some(1) {
        return Err(Error::Unsupported(
            "could not release the MariaDB migration lock".into(),
        ));
    }
    Ok(())
}

fn set_sql_mode(connection: &mut Conn, mode: &str) -> Result<(), Error> {
    connection
        .exec_drop("SET SESSION sql_mode = ?", (mode,))
        .map_err(|source| database_error("set MariaDB session sql_mode", source))
}

fn missing_settings() -> Error {
    Error::Unsupported("MariaDB did not return session settings".into())
}
