use rusqlite::{Connection, OptionalExtension, Statement as SqliteStatement, config::DbConfig};
use sqlparser::{
    ast::{
        ColumnOption, CreateIndex, CreateTable, Expr, ForeignKeyConstraint, Ident,
        IndexColumn as AstIndexColumn, ObjectName, ObjectNamePart, OrderBySort, ReferentialAction,
        Statement, TableConstraint,
    },
    dialect::SQLiteDialect,
    keywords::Keyword,
    parser::Parser,
    tokenizer::Token,
};

use crate::{
    Error,
    model::{
        Column, Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, IndexColumn,
        QualifiedName, Schema, Table,
    },
    postgres::sql::canonical_default,
    sqlite::native,
};

type ExtractedSchema = (Vec<String>, bool, Result<Schema, Error>);

pub(super) fn parse(sql: &str) -> Result<ExtractedSchema, Error> {
    let mut scratch = Connection::open_in_memory().map_err(read_error)?;
    scratch
        .set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)
        .map_err(read_error)?;
    native::load(&mut scratch, sql)?;

    let mut statement = scratch
        .prepare(
            "SELECT sql FROM main.sqlite_schema
             WHERE type IN ('table', 'index') AND sql IS NOT NULL AND name NOT GLOB 'sqlite_*'
             ORDER BY type DESC, rowid",
        )
        .map_err(read_error)?;
    let mut definitions = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(read_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(read_error)?;
    let model = project(&scratch, &definitions);
    let table_and_index_count = definitions.len();
    let mut triggers = scratch
        .prepare("SELECT sql FROM main.sqlite_schema WHERE type = 'trigger' ORDER BY rowid")
        .map_err(read_error)?;
    for trigger in triggers
        .query_map([], |row| row.get(0))
        .map_err(read_error)?
    {
        definitions.push(trigger.map_err(read_error)?);
    }
    let has_triggers = definitions.len() != table_and_index_count;
    Ok((definitions, has_triggers, model))
}

fn project(connection: &Connection, definitions: &[String]) -> Result<Schema, Error> {
    let mut schema = Schema::default();
    for sql in definitions {
        // SQLite's pragmas omit constraint names and clauses such as ON CONFLICT.
        let statements = Parser::parse_sql(&SQLiteDialect {}, sql)
            .map_err(|error| unsupported(&format!("declaration cannot be translated: {error}")))?;
        let [statement]: [Statement; 1] = statements
            .try_into()
            .map_err(|_| unsupported("unrecognized declaration"))?;
        match statement {
            Statement::CreateTable(definition) => {
                let name = logical_name(&definition.name)?;
                let table = read_table(connection, &name.name, definition)?;
                schema.tables.insert(name, table);
            }
            Statement::CreateIndex(definition) => read_index(&mut schema, definition)?,
            _ => return Err(unsupported("unrecognized declaration")),
        }
    }
    Ok(schema)
}

fn logical_name(name: &ObjectName) -> Result<QualifiedName, Error> {
    let name = match name.0.as_slice() {
        [ObjectNamePart::Identifier(name)] => &name.value,
        [
            ObjectNamePart::Identifier(schema),
            ObjectNamePart::Identifier(name),
        ] if schema.value.eq_ignore_ascii_case("main") => &name.value,
        _ => {
            return Err(unsupported(
                "only objects in the main database can be translated",
            ));
        }
    };
    Ok(QualifiedName {
        schema: "public".into(),
        name: name.to_owned(),
    })
}

#[derive(Debug)]
struct CatalogColumn {
    name: String,
    declared_type: String,
    required: bool,
    default: Option<String>,
    primary_key_position: i64,
    hidden: i64,
}

fn column_metadata(connection: &Connection, table: &str) -> Result<Vec<CatalogColumn>, Error> {
    let mut statement = table_pragma(connection, "table_xinfo", table)?;
    statement
        .query_map([], |row| {
            Ok(CatalogColumn {
                name: row.get(1)?,
                declared_type: row.get(2)?,
                required: row.get(3)?,
                default: row.get(4)?,
                primary_key_position: row.get(5)?,
                hidden: row.get(6)?,
            })
        })
        .map_err(read_error)?
        .collect::<Result<_, _>>()
        .map_err(read_error)
}

fn table_pragma<'connection>(
    connection: &'connection Connection,
    pragma: &'static str,
    table: &str,
) -> Result<SqliteStatement<'connection>, Error> {
    // Tables can use the same names as SQLite's table-valued pragma functions.
    let statement = format!("PRAGMA main.{pragma}('{}')", table.replace('\'', "''"));
    connection.prepare(&statement).map_err(read_error)
}

fn has_primary_key_index(connection: &Connection, table: &str) -> Result<bool, Error> {
    let mut statement = table_pragma(connection, "index_list", table)?;
    let origins = statement
        .query_map([], |row| row.get::<_, String>(3))
        .map_err(read_error)?;
    for origin in origins {
        if origin.map_err(read_error)? == "pk" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_table(
    connection: &Connection,
    table_name: &str,
    definition: CreateTable,
) -> Result<Table, Error> {
    if !definition.sqlite_table_options.options.is_empty() {
        return Err(unsupported(&format!(
            "table {table_name} uses STRICT or WITHOUT ROWID"
        )));
    }

    let metadata = column_metadata(connection, table_name)?;
    if metadata.len() != definition.columns.len() {
        return Err(unsupported(&format!(
            "unrecognized columns on table {table_name}"
        )));
    }
    let separate_primary_key = has_primary_key_index(connection, table_name)?;

    let mut table = Table::default();
    for (parsed, metadata) in definition.columns.into_iter().zip(metadata) {
        // INTEGER PRIMARY KEY DESC is backed by an index rather than a rowid.
        let aliased_rowid = !separate_primary_key
            && metadata.primary_key_position == 1
            && metadata.declared_type.eq_ignore_ascii_case("integer");
        if !parsed.name.value.eq_ignore_ascii_case(&metadata.name) || metadata.hidden != 0 {
            return Err(unsupported(&format!(
                "generated or unrecognized column {table_name}.{}",
                metadata.name
            )));
        }
        for option in parsed.options {
            read_column_option(
                connection,
                &metadata.name,
                &mut table,
                option.name,
                option.option,
            )?;
        }
        table
            .columns
            .push(read_column(table_name, metadata, aliased_rowid)?);
    }
    for constraint in definition.constraints {
        let constraint = read_table_constraint(connection, constraint)?;
        table.constraints.push(constraint);
    }
    for constraint in &mut table.constraints {
        let columns = match &mut constraint.kind {
            ConstraintKind::PrimaryKey(columns)
            | ConstraintKind::Unique(columns)
            | ConstraintKind::ForeignKey { columns, .. } => columns,
        };
        for column in columns {
            canonicalize_column(&table.columns, column)?;
        }
    }
    Ok(table)
}

fn read_column(table: &str, metadata: CatalogColumn, aliased_rowid: bool) -> Result<Column, Error> {
    let CatalogColumn {
        name,
        declared_type,
        required,
        default,
        primary_key_position,
        hidden: _,
    } = metadata;
    if primary_key_position != 0 && !required && !aliased_rowid {
        return Err(unsupported(&format!(
            "primary key column {table}.{name} is nullable"
        )));
    }
    let data_type = canonical_type(&declared_type).ok_or_else(|| {
        unsupported(&format!(
            "type {declared_type:?} on {table}.{name} has no portable mapping"
        ))
    })?;
    let default = default
        .as_deref()
        .map(|sql| {
            portable_default(sql, data_type).ok_or_else(|| {
                unsupported(&format!(
                    "default on {table}.{name} has no portable mapping"
                ))
            })
        })
        .transpose()?
        .flatten();
    if aliased_rowid && default.is_some() {
        return Err(unsupported(&format!(
            "rowid alias {table}.{name} has a default"
        )));
    }
    Ok(Column {
        name,
        data_type: data_type.into(),
        nullable: !required && !aliased_rowid,
        default,
        generation: if aliased_rowid {
            Generation::IdentityByDefault
        } else {
            Generation::None
        },
    })
}

fn canonical_type(sql: &str) -> Option<&'static str> {
    let leading = if let Some((kind, arguments)) = sql.trim_end().split_once('(') {
        let arguments = arguments.strip_suffix(')')?;
        // SQLite ignores type sizes. Reject other text within parentheses because
        // quoted type names can change affinity with letters in that position.
        if !arguments.bytes().any(|byte| byte.is_ascii_digit())
            || !arguments.bytes().all(|byte| {
                byte.is_ascii_digit()
                    || byte.is_ascii_whitespace()
                    || matches!(byte, b'+' | b'-' | b',' | b'.' | b'e' | b'E')
            })
        {
            return None;
        }
        kind
    } else {
        sql
    };
    let mut words = leading.split_ascii_whitespace();
    let mut kind = words.next()?.to_owned();
    for word in words {
        kind.push(' ');
        kind.push_str(word);
    }
    kind.make_ascii_lowercase();
    match kind.as_str() {
        "integer" | "int" | "tinyint" | "smallint" | "mediumint" | "bigint"
        | "unsigned big int" | "int2" | "int8" => Some("bigint"),
        "real" | "double" | "double precision" | "float" => Some("double precision"),
        "text" | "char" | "character" | "varchar" | "varying character" | "character varying"
        | "nchar" | "native character" | "nvarchar" | "clob" => Some("text"),
        "blob" => Some("bytea"),
        "numeric" | "decimal" => Some("numeric"),
        "bool" | "boolean" => Some("boolean"),
        "date" => Some("date"),
        "time" => Some("time without time zone"),
        "datetime" | "timestamp" => Some("timestamp without time zone"),
        _ => None,
    }
}

fn portable_default(sql: &str, data_type: &str) -> Option<Option<String>> {
    if data_type == "boolean"
        && let Some(Some(number)) = canonical_default(sql, "bigint")
    {
        return match number.as_str() {
            "0" => Some(Some("FALSE".into())),
            "1" => Some(Some("TRUE".into())),
            _ => None,
        };
    }
    canonical_default(sql, data_type)
}

fn read_column_option(
    connection: &Connection,
    column: &str,
    table: &mut Table,
    name: Option<Ident>,
    option: ColumnOption,
) -> Result<(), Error> {
    let kind = match option {
        ColumnOption::PrimaryKey(_) => ConstraintKind::PrimaryKey(vec![column.to_owned()]),
        ColumnOption::Unique(_) => ConstraintKind::Unique(vec![column.to_owned()]),
        ColumnOption::ForeignKey(key) => {
            read_foreign_key(connection, key, vec![column.to_owned()])?
        }
        ColumnOption::Null | ColumnOption::NotNull | ColumnOption::Default(_) if name.is_none() => {
            return Ok(());
        }
        ColumnOption::DialectSpecific(tokens)
            if name.is_none()
                && matches!(tokens.as_slice(), [Token::Word(word)]
                    if matches!(word.keyword, Keyword::ASC | Keyword::AUTOINCREMENT)) =>
        {
            return Ok(());
        }
        option => return Err(unsupported(&format!("column option {option} on {column}"))),
    };
    table.constraints.push(Constraint {
        name: name.map(|name| name.value),
        kind,
    });
    Ok(())
}

fn read_table_constraint(
    connection: &Connection,
    constraint: TableConstraint,
) -> Result<Constraint, Error> {
    let (name, kind) = match constraint {
        TableConstraint::PrimaryKey(key) => (
            key.name,
            ConstraintKind::PrimaryKey(key_columns(key.columns)?),
        ),
        TableConstraint::Unique(key) => {
            (key.name, ConstraintKind::Unique(key_columns(key.columns)?))
        }
        TableConstraint::ForeignKey(mut key) => (key.name.take(), {
            let columns = std::mem::take(&mut key.columns)
                .into_iter()
                .map(|column| column.value)
                .collect();
            read_foreign_key(connection, key, columns)?
        }),
        constraint => return Err(unsupported(&format!("table constraint {constraint}"))),
    };
    Ok(Constraint {
        name: name.map(|name| name.value),
        kind,
    })
}

fn key_columns(columns: Vec<AstIndexColumn>) -> Result<Vec<String>, Error> {
    columns
        .into_iter()
        .map(|column| {
            let column = index_column(column)?;
            if column.descending {
                return Err(unsupported("descending constraint key"));
            }
            Ok(column.name)
        })
        .collect()
}

fn read_foreign_key(
    connection: &Connection,
    key: ForeignKeyConstraint,
    columns: Vec<String>,
) -> Result<ConstraintKind, Error> {
    if key.characteristics.is_some() || key.match_kind.is_some() {
        return Err(unsupported("foreign key MATCH or deferrability clause"));
    }
    let mut referenced_table = logical_name(&key.foreign_table)?;
    let mut referenced_columns = key
        .referred_columns
        .into_iter()
        .map(|column| column.value)
        .collect::<Vec<_>>();
    let actual_name: Option<String> = connection
        .query_row(
            "SELECT name FROM main.sqlite_schema WHERE type = 'table' AND name = ?1 COLLATE NOCASE",
            [&referenced_table.name],
            |row| row.get(0),
        )
        .optional()
        .map_err(read_error)?;
    if let Some(actual_name) = actual_name {
        referenced_table.name = actual_name;
        let mut metadata = column_metadata(connection, &referenced_table.name)?;
        if referenced_columns.is_empty() {
            metadata.retain(|column| column.primary_key_position != 0);
            metadata.sort_unstable_by_key(|column| column.primary_key_position);
            referenced_columns = metadata.into_iter().map(|column| column.name).collect();
        } else {
            for column in &mut referenced_columns {
                let actual = metadata
                    .iter()
                    .find(|actual| actual.name.eq_ignore_ascii_case(column))
                    .ok_or_else(|| unknown_column(column))?;
                column.clone_from(&actual.name);
            }
        }
    } else if referenced_columns.is_empty() {
        return Err(unsupported(&format!(
            "implicit foreign key target {} must be declared",
            referenced_table.name
        )));
    }
    if columns.len() != referenced_columns.len() {
        return Err(Error::InvalidSchema(format!(
            "SQLite foreign key to {} has mismatched column counts",
            referenced_table.name
        )));
    }
    Ok(ConstraintKind::ForeignKey {
        columns,
        referenced_table,
        referenced_columns,
        on_update: foreign_key_action(key.on_update),
        on_delete: foreign_key_action(key.on_delete),
    })
}

fn foreign_key_action(action: Option<ReferentialAction>) -> ForeignKeyAction {
    match action {
        None | Some(ReferentialAction::NoAction) => ForeignKeyAction::NoAction,
        Some(ReferentialAction::Restrict) => ForeignKeyAction::Restrict,
        Some(ReferentialAction::Cascade) => ForeignKeyAction::Cascade,
        Some(ReferentialAction::SetNull) => ForeignKeyAction::SetNull,
        Some(ReferentialAction::SetDefault) => ForeignKeyAction::SetDefault,
    }
}

fn read_index(schema: &mut Schema, definition: CreateIndex) -> Result<(), Error> {
    let name = logical_name(
        definition
            .name
            .as_ref()
            .ok_or_else(|| unsupported("unnamed index"))?,
    )?
    .name;
    if definition.predicate.is_some() {
        return Err(unsupported(&format!("partial index {name}")));
    }
    let table_name = logical_name(&definition.table_name)?;
    let table = schema
        .tables
        .iter_mut()
        .find_map(|(name, table)| {
            name.name
                .eq_ignore_ascii_case(&table_name.name)
                .then_some(table)
        })
        .ok_or_else(|| {
            Error::InvalidSchema(format!("SQLite index {name} targets undeclared table"))
        })?;
    let columns = definition
        .columns
        .into_iter()
        .map(|column| {
            let mut column = index_column(column)?;
            canonicalize_column(&table.columns, &mut column.name)
                .map_err(|_| unsupported(&format!("expression index {name}")))?;
            Ok(column)
        })
        .collect::<Result<_, Error>>()?;
    table.indexes.push(Index {
        name,
        columns,
        unique: definition.unique,
    });
    Ok(())
}

fn index_column(column: AstIndexColumn) -> Result<IndexColumn, Error> {
    let Expr::Identifier(name) = column.column.expr else {
        return Err(unsupported(
            "expression or collation in index or constraint",
        ));
    };
    let descending = match column.column.options.sort {
        None | Some(OrderBySort::Asc) => false,
        Some(OrderBySort::Desc) => true,
        Some(OrderBySort::Using(_)) => return Err(unsupported("index ordering operator")),
    };
    Ok(IndexColumn {
        name: name.value,
        descending,
        nulls_first: !descending,
    })
}

fn canonicalize_column(columns: &[Column], column: &mut String) -> Result<(), Error> {
    let actual = columns
        .iter()
        .find(|actual| actual.name.eq_ignore_ascii_case(column))
        .ok_or_else(|| unknown_column(column))?;
    column.clone_from(&actual.name);
    Ok(())
}

fn unknown_column(column: &str) -> Error {
    Error::InvalidSchema(format!(
        "SQLite definition references unknown column {column}"
    ))
}

fn unsupported(feature: &str) -> Error {
    Error::Unsupported(format!("SQLite {feature}"))
}

fn read_error(source: rusqlite::Error) -> Error {
    Error::SqliteDatabase {
        operation: "read SQLite source schema".into(),
        source,
    }
}
