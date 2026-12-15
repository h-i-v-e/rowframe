use std::collections::BTreeSet;
use std::fmt::Write as _;

use crate::model::{
    Column, Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, QualifiedName, Schema,
    Table,
};
use crate::{Error, IdentityAlways, IndexNullOrdering, SqliteOptions};

use super::storage::Storage;

pub(super) fn convert_postgres(
    schema: &Schema,
    options: &SqliteOptions,
) -> Result<Vec<String>, Error> {
    validate_schema(schema, options)?;

    let mut statements = schema
        .tables
        .iter()
        .map(|(name, table)| create_table(name, table, options))
        .collect::<Result<Vec<_>, _>>()?;
    for (name, table) in &schema.tables {
        statements.extend(
            table
                .indexes
                .iter()
                .map(|index| create_index(&name.name, index)),
        );
    }
    Ok(statements)
}

fn validate_schema(schema: &Schema, options: &SqliteOptions) -> Result<(), Error> {
    for namespace in &schema.schemas {
        validate_namespace(namespace)?;
    }

    let mut relations = BTreeSet::new();
    for (name, table) in &schema.tables {
        validate_namespace(&name.schema)?;
        insert_relation(&mut relations, &name.name)?;
        for index in &table.indexes {
            insert_relation(&mut relations, &index.name)?;
            if options.index_null_ordering == IndexNullOrdering::RejectDifferences {
                validate_index_null_ordering(name, table, index)?;
            }
        }
        validate_column_names(name, table)?;
    }
    Ok(())
}

fn validate_index_null_ordering(
    name: &QualifiedName,
    table: &Table,
    index: &Index,
) -> Result<(), Error> {
    for key in &index.columns {
        if key.nulls_first == key.descending
            && table
                .columns
                .iter()
                .any(|column| column.nullable && column.name.eq_ignore_ascii_case(&key.name))
        {
            return Err(Error::Unsupported(format!(
                "NULL ordering for {}.{} index {} column {} differs in SQLite",
                name.schema, name.name, index.name, key.name
            )));
        }
    }
    Ok(())
}

fn validate_namespace(namespace: &str) -> Result<(), Error> {
    if matches!(namespace, "public" | "main") {
        Ok(())
    } else {
        Err(Error::Unsupported(format!(
            "PostgreSQL schema {namespace} cannot be mapped to SQLite main"
        )))
    }
}

fn insert_relation(names: &mut BTreeSet<String>, name: &str) -> Result<(), Error> {
    let key = name.to_ascii_lowercase();
    if key.starts_with("sqlite_") {
        return Err(Error::InvalidSchema(format!(
            "name {name} is reserved by SQLite"
        )));
    }
    if !names.insert(key) {
        return Err(Error::InvalidSchema(format!(
            "duplicate table or index name {name} in SQLite main"
        )));
    }
    Ok(())
}

fn validate_column_names(name: &QualifiedName, table: &Table) -> Result<(), Error> {
    let mut columns = BTreeSet::new();
    for column in &table.columns {
        if !columns.insert(column.name.to_ascii_lowercase()) {
            return Err(Error::InvalidSchema(format!(
                "duplicate SQLite column {} in {}.{}",
                column.name, name.schema, name.name
            )));
        }
    }
    Ok(())
}

fn create_table(
    name: &QualifiedName,
    table: &Table,
    options: &SqliteOptions,
) -> Result<String, Error> {
    let single_primary_key = table.constraints.iter().find_map(|constraint| {
        if let ConstraintKind::PrimaryKey(columns) = &constraint.kind
            && let [column] = columns.as_slice()
        {
            Some((column.as_str(), constraint))
        } else {
            None
        }
    });

    let mut sql = format!("CREATE TABLE {} (", qualified(&name.name));
    let mut inline_primary_key = false;
    for (position, column) in table.columns.iter().enumerate() {
        if position != 0 {
            sql.push_str(", ");
        }
        let primary_key = single_primary_key
            .filter(|(key, _)| *key == column.name)
            .map(|(_, constraint)| constraint);
        inline_primary_key |= write_column(&mut sql, name, column, primary_key, options)?;
    }
    for constraint in &table.constraints {
        if inline_primary_key && matches!(constraint.kind, ConstraintKind::PrimaryKey(_)) {
            continue;
        }
        sql.push_str(", ");
        write_constraint(&mut sql, constraint)?;
    }
    sql.push(')');
    Ok(sql)
}

fn write_column(
    sql: &mut String,
    table: &QualifiedName,
    column: &Column,
    primary_key: Option<&Constraint>,
    options: &SqliteOptions,
) -> Result<bool, Error> {
    let storage = Storage::for_type(&column.data_type, options).ok_or_else(|| {
        Error::Unsupported(format!(
            "type {} on {}.{}.{} has no mapping under the SQLite translation options",
            column.data_type, table.schema, table.name, column.name
        ))
    })?;
    if column.generation == Generation::IdentityAlways
        && options.identity_always == IdentityAlways::Reject
    {
        return Err(Error::Unsupported(format!(
            "GENERATED ALWAYS AS IDENTITY on {}.{}.{} cannot prevent explicit values in SQLite",
            table.schema, table.name, column.name
        )));
    }

    let data_type = storage.data_type();
    let generated = column.generation != Generation::None;
    if generated && (data_type != "INTEGER" || primary_key.is_none()) {
        return Err(Error::Unsupported(format!(
            "sequence-backed column {}.{}.{} must be a single-column integer primary key for SQLite",
            table.schema, table.name, column.name
        )));
    }

    // Only the exact type INTEGER aliases a SQLite rowid and auto-generates IDs.
    let data_type = if data_type == "INTEGER" && primary_key.is_some() && !generated {
        "INT"
    } else {
        data_type
    };
    let identifier = quote_identifier(&column.name);
    write!(sql, "{identifier} {data_type}").unwrap();
    if !column.nullable {
        sql.push_str(" NOT NULL");
    }
    if let Some(default) = &column.default {
        sql.push_str(" DEFAULT ");
        storage.write_default(sql, default);
    }
    storage.write_check(sql, &identifier);
    if let Some(primary_key) = primary_key.filter(|_| generated) {
        sql.push(' ');
        write_constraint_name(sql, primary_key.name.as_deref());
        sql.push_str("PRIMARY KEY AUTOINCREMENT");
    }
    Ok(generated)
}

fn write_constraint(sql: &mut String, constraint: &Constraint) -> Result<(), Error> {
    write_constraint_name(sql, constraint.name.as_deref());
    match &constraint.kind {
        ConstraintKind::PrimaryKey(columns) => {
            sql.push_str("PRIMARY KEY ");
            write_columns(sql, columns);
        }
        ConstraintKind::Unique(columns) => {
            sql.push_str("UNIQUE ");
            write_columns(sql, columns);
        }
        ConstraintKind::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            on_update,
            on_delete,
        } => {
            validate_namespace(&referenced_table.schema)?;
            sql.push_str("FOREIGN KEY ");
            write_columns(sql, columns);
            write!(
                sql,
                " REFERENCES {} ",
                quote_identifier(&referenced_table.name)
            )
            .unwrap();
            write_columns(sql, referenced_columns);
            write_action(sql, "UPDATE", *on_update);
            write_action(sql, "DELETE", *on_delete);
        }
    }
    Ok(())
}

fn write_columns(sql: &mut String, columns: &[String]) {
    sql.push('(');
    for (position, column) in columns.iter().enumerate() {
        if position != 0 {
            sql.push_str(", ");
        }
        sql.push_str(&quote_identifier(column));
    }
    sql.push(')');
}

fn write_constraint_name(sql: &mut String, name: Option<&str>) {
    if let Some(name) = name {
        write!(sql, "CONSTRAINT {} ", quote_identifier(name)).unwrap();
    }
}

fn write_action(sql: &mut String, event: &str, action: ForeignKeyAction) {
    let action = match action {
        ForeignKeyAction::NoAction => return,
        ForeignKeyAction::Restrict => "RESTRICT",
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::SetDefault => "SET DEFAULT",
    };
    write!(sql, " ON {event} {action}").unwrap();
}

fn create_index(table: &str, index: &Index) -> String {
    let unique = if index.unique { "UNIQUE " } else { "" };
    let mut sql = format!(
        "CREATE {unique}INDEX {} ON {} (",
        qualified(&index.name),
        quote_identifier(table)
    );
    for (position, column) in index.columns.iter().enumerate() {
        if position != 0 {
            sql.push_str(", ");
        }
        sql.push_str(&quote_identifier(&column.name));
        // SQLite indexes use the engine's fixed NULL ordering.
        if column.descending {
            sql.push_str(" DESC");
        }
    }
    sql.push(')');
    sql
}

pub(super) fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

pub(super) fn qualified(identifier: &str) -> String {
    format!("\"main\".{}", quote_identifier(identifier))
}
