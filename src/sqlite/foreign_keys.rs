use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension};

use crate::Error;

use super::{database_error, sql::quote_identifier};

pub(super) fn verify(
    connection: &Connection,
    changed: &BTreeSet<String>,
    dropped: &BTreeSet<String>,
) -> Result<(), Error> {
    if changed.is_empty() && dropped.is_empty() {
        return Ok(());
    }

    let tables = table_names(connection)?;
    for (key, table) in &tables {
        let parents = parent_names(connection, table)?;
        if let Some(parent) = parents.iter().find(|parent| dropped.contains(*parent)) {
            return Err(Error::Unsupported(format!(
                "cannot drop SQLite table {parent}: it is referenced by {table}"
            )));
        }
        if changed.contains(key) || parents.iter().any(|parent| changed.contains(parent)) {
            if let Some(parent) = parents.iter().find(|parent| !tables.contains_key(*parent)) {
                return Err(Error::InvalidSchema(format!(
                    "SQLite table {table} references missing table {parent}"
                )));
            }
            check_rows(connection, table)?;
        }
    }
    Ok(())
}

fn table_names(connection: &Connection) -> Result<BTreeMap<String, String>, Error> {
    let read_error = |source| database_error("read SQLite table names", source);
    let mut statement = connection
        .prepare("SELECT name FROM main.sqlite_schema WHERE type = 'table'")
        .map_err(read_error)?;
    let rows = statement
        .query_map([], |row| {
            let name: String = row.get(0)?;
            Ok((name.to_ascii_lowercase(), name))
        })
        .map_err(read_error)?;
    rows.collect::<Result<_, _>>().map_err(read_error)
}

fn parent_names(connection: &Connection, table: &str) -> Result<BTreeSet<String>, Error> {
    let query = format!("PRAGMA main.foreign_key_list({})", quote_identifier(table));
    let read_error = |source| database_error(&query, source);
    let mut statement = connection.prepare(&query).map_err(read_error)?;
    let rows = statement
        .query_map([], |row| {
            let name: String = row.get(2)?;
            Ok(name.to_ascii_lowercase())
        })
        .map_err(read_error)?;
    rows.collect::<Result<_, _>>().map_err(read_error)
}

fn check_rows(connection: &Connection, table: &str) -> Result<(), Error> {
    let query = format!("PRAGMA main.foreign_key_check({})", quote_identifier(table));
    let violation = connection
        .query_row(&query, [], |row| row.get::<_, String>(2))
        .optional()
        .map_err(|source| database_error(&query, source))?;
    if let Some(parent) = violation {
        return Err(Error::InvalidSchema(format!(
            "existing rows in SQLite table {table} violate a foreign key referencing {parent}"
        )));
    }
    Ok(())
}
