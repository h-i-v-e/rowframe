use std::collections::BTreeMap;

use rusqlite::Connection;

use crate::schema::{ColumnType, IntegerWidth};
use crate::{Error, Schema, SqliteOptions};

use super::super::{ExprType, Projection, QueryTypeError};

pub(super) fn read(
    schema: &Schema,
    storage: &SqliteOptions,
) -> Result<BTreeMap<String, Vec<Projection>>, QueryTypeError> {
    // Only the desired, previously validated DDL runs. The query being analyzed
    // stays in the Rust AST throughout analysis.
    let (database, _) = crate::sqlite::prepare_schema(schema, storage)?;
    let mut tables = database.prepare(
        "SELECT name FROM main.sqlite_schema WHERE type IN ('table', 'view') AND name NOT GLOB 'sqlite_*'",
    ).map_err(sqlite_error)?;
    let names = tables
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(sqlite_error)?;
    names
        .map(|name| {
            let name = name.map_err(sqlite_error)?;
            let columns = sqlite_columns(&database, &name)?;
            Ok((name.to_ascii_lowercase(), columns))
        })
        .collect()
}

fn sqlite_columns(database: &Connection, table: &str) -> Result<Vec<Projection>, QueryTypeError> {
    let query = format!(
        "PRAGMA main.table_xinfo(\"{}\")",
        table.replace('"', "\"\"")
    );
    let mut statement = database.prepare(&query).map_err(sqlite_error)?;
    let rows = statement
        .query_map([], |row| {
            let hidden: i64 = row.get(6)?;
            let name: String = row.get(1)?;
            let declared: String = row.get(2)?;
            Ok((hidden != 1).then(|| Projection {
                name: Some(name),
                ty: sqlite_type(&declared),
                span: None,
                nullable: true,
            }))
        })
        .map_err(sqlite_error)?;
    rows.filter_map(Result::transpose)
        .collect::<Result<_, _>>()
        .map_err(sqlite_error)
}

fn sqlite_type(declared: &str) -> ExprType {
    let declared = declared.to_ascii_uppercase();
    let ty = if declared.contains("INT") {
        ColumnType::Integer(IntegerWidth::Big)
    } else if ["CHAR", "CLOB", "TEXT"]
        .iter()
        .any(|name| declared.contains(name))
    {
        ColumnType::Text
    } else if declared.contains("BLOB") {
        ColumnType::Bytes
    } else if ["REAL", "FLOA", "DOUB"]
        .iter()
        .any(|name| declared.contains(name))
    {
        ColumnType::Double
    } else {
        // NUMERIC affinity, ANY and undeclared types may hold varying storage classes.
        return ExprType::Dynamic;
    };
    ExprType::Known(ty)
}

fn sqlite_error(source: rusqlite::Error) -> QueryTypeError {
    Error::SqliteDatabase {
        operation: "read SQLite query schema".into(),
        source,
    }
    .into()
}
