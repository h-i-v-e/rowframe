use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt::Write as _;

use crate::model::{
    Column, Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, IndexColumn,
    QualifiedName, Schema, Table,
};
use crate::{Error, IdentityAlways, IndexNullOrdering, MariaDbOptions, MariaDbUnboundedNumeric};

mod defaults;
mod types;

pub(super) use defaults::canonical_default;
use defaults::current_time_default;
pub(super) use types::canonical_type;
use types::{decimal_type, integer_limits, postgres_temporal, temporal_precision};

pub(super) fn project_postgres(
    schema: Schema,
    database: &str,
    options: &MariaDbOptions,
) -> Result<Schema, Error> {
    for namespace in &schema.schemas {
        validate_postgres_namespace(namespace, database)?;
    }

    let mut projected = Schema::default();
    if !schema.schemas.is_empty() {
        projected.schemas.insert(database.to_owned());
    }

    for (mut name, mut table) in schema.tables {
        project_name(&mut name, database)?;
        if options.index_null_ordering == IndexNullOrdering::RejectDifferences {
            require_index_null_ordering(&name, &table)?;
        }
        for column in &mut table.columns {
            project_column(&name, column, options)?;
        }
        for constraint in &mut table.constraints {
            if let ConstraintKind::ForeignKey {
                referenced_table, ..
            } = &mut constraint.kind
            {
                project_name(referenced_table, database)?;
            }
        }

        match projected.tables.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(table);
            }
            Entry::Occupied(entry) => {
                return Err(Error::InvalidSchema(format!(
                    "duplicate table {} after PostgreSQL namespace mapping",
                    qualified(entry.key())
                )));
            }
        }
    }
    validate_schema(&mut projected, database)?;
    Ok(projected)
}

fn require_index_null_ordering(name: &QualifiedName, table: &Table) -> Result<(), Error> {
    for index in &table.indexes {
        if let Some(key) = index.columns.iter().find(|key| {
            // MariaDB sorts NULLs first for ascending keys and last for descending keys.
            key.nulls_first == key.descending
                && table
                    .columns
                    .iter()
                    .any(|column| column.name == key.name && column.nullable)
        }) {
            return Err(Error::Unsupported(format!(
                "PostgreSQL index {} on {} orders NULL values differently from MariaDB for column {}",
                quote_identifier(&index.name),
                qualified(name),
                quote_identifier(&key.name)
            )));
        }
    }
    Ok(())
}

fn validate_postgres_namespace(namespace: &str, database: &str) -> Result<(), Error> {
    if namespace == "public" || namespace == database {
        Ok(())
    } else {
        Err(Error::Unsupported(format!(
            "PostgreSQL schema {namespace} cannot be mapped to MariaDB database {database}"
        )))
    }
}

fn project_name(name: &mut QualifiedName, database: &str) -> Result<(), Error> {
    validate_postgres_namespace(&name.schema, database)?;
    if name.schema != database {
        name.schema = database.to_owned();
    }
    Ok(())
}

fn project_column(
    table: &QualifiedName,
    column: &mut Column,
    options: &MariaDbOptions,
) -> Result<(), Error> {
    if column.generation == Generation::IdentityAlways
        && options.identity_always == IdentityAlways::Reject
    {
        return Err(Error::Unsupported(format!(
            "MariaDB AUTO_INCREMENT permits explicit values for PostgreSQL GENERATED ALWAYS column {}.{}",
            qualified(table),
            quote_identifier(&column.name)
        )));
    }
    let postgres_type = column.data_type.as_str();
    let mapped = match postgres_type {
        "integer" => Some("int".into()),
        "boolean" => Some("tinyint".into()),
        "real" => Some("float".into()),
        "double precision" => Some("double".into()),
        "character varying" | "text" => Some("longtext".into()),
        "bytea" => Some("longblob".into()),
        "numeric" => match options.unbounded_numeric {
            MariaDbUnboundedNumeric::Reject => None,
            MariaDbUnboundedNumeric::Decimal { precision, scale } => Some(
                decimal_type(precision.into(), scale.into()).ok_or_else(|| {
                    Error::InvalidSchema(format!(
                        "invalid MariaDB DECIMAL({precision},{scale}) mapping for unbounded PostgreSQL NUMERIC"
                    ))
                })?,
            ),
        },
        name if name.starts_with("timestamp") || name.starts_with("time") => {
            postgres_temporal(name, options.timestamp_with_time_zone)
        }
        name if !name.ends_with("[]") => canonical_type(name),
        _ => None,
    };
    column.data_type = mapped.ok_or_else(|| {
        Error::Unsupported(format!(
            "PostgreSQL type {} on {}.{} has no supported MariaDB mapping",
            column.data_type,
            qualified(table),
            quote_identifier(&column.name)
        ))
    })?;
    if column.generation != Generation::None {
        column.generation = Generation::IdentityByDefault;
    }
    if column.default.as_deref() == Some("LOCALTIME") {
        let precision = temporal_precision(&column.data_type).expect("mapped PostgreSQL TIME");
        column.default = Some(current_time_default(precision));
    }
    Ok(())
}

pub(super) fn validate_schema(schema: &mut Schema, database: &str) -> Result<(), Error> {
    validate_relation_identifier(database)?;
    if schema.schemas.iter().any(|namespace| namespace != database) {
        return Err(Error::Unsupported(format!(
            "only the selected MariaDB database {database} can be declared"
        )));
    }

    let mut foreign_key_names = BTreeSet::new();
    for (name, table) in &mut schema.tables {
        validate_table_name(name, database)?;
        normalize_table(name, table, &mut foreign_key_names)?;
    }
    for (name, table) in &schema.tables {
        for constraint in &table.constraints {
            validate_reference(schema, name, table, constraint)?;
        }
    }
    Ok(())
}

fn validate_table_name(name: &QualifiedName, database: &str) -> Result<(), Error> {
    if name.schema != database {
        return Err(Error::Unsupported(format!(
            "table {} is outside the selected MariaDB database {database}",
            qualified(name)
        )));
    }
    validate_relation_identifier(&name.name)
}

fn normalize_table(
    name: &QualifiedName,
    table: &mut Table,
    foreign_key_names: &mut BTreeSet<String>,
) -> Result<(), Error> {
    if table.columns.is_empty() || table.columns.len() > 1017 {
        return Err(Error::InvalidSchema(format!(
            "MariaDB table {} must declare between 1 and 1017 columns",
            qualified(name)
        )));
    }

    let columns = table.columns.iter_mut().enumerate().try_fold(
        BTreeMap::new(),
        |mut columns, (position, column)| {
            normalize_column(name, column)?;
            if columns
                .insert(column.name.to_lowercase(), position)
                .is_some()
            {
                return Err(Error::InvalidSchema(format!(
                    "duplicate MariaDB column {}.{}",
                    qualified(name),
                    quote_identifier(&column.name)
                )));
            }
            Ok(columns)
        },
    )?;

    normalize_keys(name, table, &columns, foreign_key_names)?;

    let primary_key = table.constraints.iter().find_map(|constraint| {
        if let ConstraintKind::PrimaryKey(columns) = &constraint.kind {
            Some(columns.as_slice())
        } else {
            None
        }
    });

    for column in &mut table.columns {
        let in_primary_key = primary_key.is_some_and(|key| key.contains(&column.name));
        if in_primary_key {
            column.nullable = false;
        }
        if column.generation != Generation::None
            && (!primary_key.is_some_and(|key| key.len() == 1 && in_primary_key)
                || integer_limits(&column.data_type).is_none()
                || column.default.is_some())
        {
            return Err(Error::Unsupported(format!(
                "AUTO_INCREMENT column {}.{} must be a single-column integer primary key without a default",
                qualified(name),
                quote_identifier(&column.name)
            )));
        }
    }
    Ok(())
}

fn normalize_column(table: &QualifiedName, column: &mut Column) -> Result<(), Error> {
    validate_identifier(&column.name)?;
    column.data_type = canonical_type(&column.data_type).ok_or_else(|| {
        Error::Unsupported(format!(
            "MariaDB type {} on {}.{}",
            column.data_type,
            qualified(table),
            quote_identifier(&column.name)
        ))
    })?;
    if let Some(default) = &column.default {
        column.default = canonical_default(default, &column.data_type).ok_or_else(|| {
            Error::Unsupported(format!(
                "default on {}.{} must be a supported constant or temporal expression",
                qualified(table),
                quote_identifier(&column.name)
            ))
        })?;
    }
    Ok(())
}

fn normalize_keys(
    name: &QualifiedName,
    table: &mut Table,
    columns: &BTreeMap<String, usize>,
    foreign_key_names: &mut BTreeSet<String>,
) -> Result<(), Error> {
    let mut index_names = BTreeSet::from(["primary".to_owned()]);
    for index in &mut table.indexes {
        insert_index_name(name, &mut index_names, &index.name)?;
        normalize_index(name, &table.columns, columns, index)?;
    }

    // Reserve explicit key names before assigning names to unnamed UNIQUE keys.
    for constraint in &table.constraints {
        if matches!(constraint.kind, ConstraintKind::Unique(_))
            && let Some(key) = &constraint.name
        {
            insert_index_name(name, &mut index_names, key)?;
        }
    }

    let mut primary = false;
    let mut constraints = Vec::new();
    for mut constraint in std::mem::take(&mut table.constraints) {
        let key = match &mut constraint.kind {
            ConstraintKind::PrimaryKey(key)
            | ConstraintKind::Unique(key)
            | ConstraintKind::ForeignKey { columns: key, .. } => key,
        };
        validate_key_length(name, key.len())?;
        normalize_key_columns(name, &table.columns, columns, key.iter_mut())?;

        match constraint.kind {
            ConstraintKind::PrimaryKey(ref key) => {
                if std::mem::replace(&mut primary, true) {
                    return Err(Error::InvalidSchema(format!(
                        "multiple primary keys on {}",
                        qualified(name)
                    )));
                }
                validate_index_types(name, &table.columns, columns, key, true)?;
                constraint.name = None;
                constraints.push(constraint);
            }
            ConstraintKind::Unique(key) => {
                table.indexes.push(Index {
                    name: constraint
                        .name
                        .unwrap_or_else(|| allocate_index_name(&mut index_names, &key[0])),
                    columns: key
                        .into_iter()
                        .map(|name| IndexColumn {
                            name,
                            descending: false,
                            nulls_first: true,
                        })
                        .collect(),
                    unique: true,
                });
            }
            ConstraintKind::ForeignKey {
                ref mut on_update,
                ref mut on_delete,
                ..
            } => {
                if let Some(key) = &constraint.name {
                    validate_identifier(key)?;
                    if !foreign_key_names.insert(key.to_lowercase()) {
                        return Err(Error::InvalidSchema(format!(
                            "duplicate MariaDB foreign key name {key} in {}",
                            name.schema
                        )));
                    }
                }
                *on_update = normalize_action(*on_update)?;
                *on_delete = normalize_action(*on_delete)?;
                if constraints.iter().any(|existing: &Constraint| {
                    existing.kind == constraint.kind
                        && (constraint.name.is_none() || existing.name.is_none())
                }) {
                    return Err(Error::InvalidSchema(format!(
                        "repeated unnamed foreign key on {}",
                        qualified(name)
                    )));
                }
                constraints.push(constraint);
            }
        }
    }
    if table.indexes.len() > 64 {
        return Err(Error::Unsupported(format!(
            "MariaDB table {} exceeds 64 secondary indexes",
            qualified(name)
        )));
    }
    table.constraints = constraints;
    Ok(())
}

fn insert_index_name(
    table: &QualifiedName,
    names: &mut BTreeSet<String>,
    name: &str,
) -> Result<(), Error> {
    validate_identifier(name)?;
    if !names.insert(name.to_lowercase()) {
        return Err(Error::InvalidSchema(format!(
            "duplicate or reserved index name {name} on {}",
            qualified(table)
        )));
    }
    Ok(())
}

fn allocate_index_name(names: &mut BTreeSet<String>, base: &str) -> String {
    if names.insert(base.to_lowercase()) {
        return base.to_owned();
    }
    for number in 2.. {
        let suffix = format!("_{number}");
        let prefix: String = base.chars().take(64 - suffix.len()).collect();
        let name = format!("{prefix}{suffix}");
        if names.insert(name.to_lowercase()) {
            return name;
        }
    }
    unreachable!()
}

fn normalize_index(
    table: &QualifiedName,
    definitions: &[Column],
    columns: &BTreeMap<String, usize>,
    index: &mut Index,
) -> Result<(), Error> {
    validate_key_length(table, index.columns.len())?;
    normalize_key_columns(
        table,
        definitions,
        columns,
        index.columns.iter_mut().map(|column| &mut column.name),
    )?;
    for column in &mut index.columns {
        column.nulls_first = !column.descending;
    }
    validate_index_types(
        table,
        definitions,
        columns,
        index.columns.iter().map(|column| &column.name),
        !index.unique || index.columns.iter().any(|column| column.descending),
    )
}

fn validate_key_length(table: &QualifiedName, length: usize) -> Result<(), Error> {
    if !(1..=32).contains(&length) {
        return Err(Error::InvalidSchema(format!(
            "MariaDB keys on {} require between 1 and 32 columns",
            qualified(table)
        )));
    }
    Ok(())
}

fn normalize_key_columns<'a>(
    table: &QualifiedName,
    definitions: &[Column],
    positions: &BTreeMap<String, usize>,
    names: impl IntoIterator<Item = &'a mut String>,
) -> Result<(), Error> {
    let mut seen = BTreeSet::new();
    for name in names {
        let key = name.to_lowercase();
        let position = positions.get(&key).ok_or_else(|| {
            Error::InvalidSchema(format!("unknown column {}.{name}", qualified(table)))
        })?;
        if !seen.insert(position) {
            return Err(Error::InvalidSchema(format!(
                "duplicate key column {}.{name}",
                qualified(table)
            )));
        }
        let declared = &definitions[*position].name;
        if name != declared {
            name.clone_from(declared);
        }
    }
    Ok(())
}

fn validate_index_types<'a>(
    table: &QualifiedName,
    definitions: &[Column],
    positions: &BTreeMap<String, usize>,
    names: impl IntoIterator<Item = &'a String>,
    requires_btree: bool,
) -> Result<(), Error> {
    if requires_btree {
        for name in names {
            let column = &definitions[positions[&name.to_lowercase()]];
            if is_large_object(&column.data_type) {
                return Err(Error::Unsupported(format!(
                    "MariaDB index on {}.{name} would need a text or binary prefix",
                    qualified(table)
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn is_large_object(data_type: &str) -> bool {
    data_type.ends_with("text") || data_type.ends_with("blob")
}

fn normalize_action(action: ForeignKeyAction) -> Result<ForeignKeyAction, Error> {
    match action {
        ForeignKeyAction::Restrict => Ok(ForeignKeyAction::NoAction),
        ForeignKeyAction::SetDefault => Err(Error::Unsupported(
            "MariaDB InnoDB foreign keys do not support SET DEFAULT".into(),
        )),
        action => Ok(action),
    }
}

fn validate_reference(
    schema: &Schema,
    name: &QualifiedName,
    table: &Table,
    constraint: &Constraint,
) -> Result<(), Error> {
    let ConstraintKind::ForeignKey {
        columns,
        referenced_table,
        referenced_columns,
        on_update,
        on_delete,
    } = &constraint.kind
    else {
        return Ok(());
    };
    validate_table_name(referenced_table, &name.schema)?;
    if columns.len() != referenced_columns.len() {
        return Err(Error::InvalidSchema(format!(
            "foreign key column counts differ on {}",
            qualified(name)
        )));
    }

    let target = schema.tables.get(referenced_table);
    let mut seen = BTreeSet::new();
    for (local, referenced) in columns.iter().zip(referenced_columns) {
        validate_identifier(referenced)?;
        if !seen.insert(referenced.to_lowercase()) {
            return Err(Error::InvalidSchema(format!(
                "duplicate referenced column {}.{referenced}",
                qualified(referenced_table)
            )));
        }
        let column = table
            .columns
            .iter()
            .find(|column| column.name == *local)
            .unwrap();
        if is_large_object(&column.data_type) {
            return Err(Error::Unsupported(format!(
                "MariaDB foreign key on {}.{local} requires a non-LOB column",
                qualified(name)
            )));
        }
        if matches!(
            (on_update, on_delete),
            (ForeignKeyAction::SetNull, _) | (_, ForeignKeyAction::SetNull)
        ) && !column.nullable
        {
            return Err(Error::InvalidSchema(format!(
                "SET NULL foreign key on non-nullable column {}.{local}",
                qualified(name)
            )));
        }
        if let Some(target) = target {
            let target_column = target
                .columns
                .iter()
                .find(|column| same_identifier(&column.name, referenced))
                .ok_or_else(|| {
                    Error::InvalidSchema(format!(
                        "unknown referenced column {}.{referenced}",
                        qualified(referenced_table)
                    ))
                })?;
            if !compatible_foreign_types(&column.data_type, &target_column.data_type) {
                return Err(Error::Unsupported(format!(
                    "MariaDB foreign key {}.{local} and {}.{referenced} use incompatible types",
                    qualified(name),
                    qualified(referenced_table)
                )));
            }
        }
    }

    if let Some(target) = target
        && !has_reference_index(target, referenced_columns)
    {
        return Err(Error::InvalidSchema(format!(
            "no matching referenced index on {} for a foreign key on {}",
            qualified(referenced_table),
            qualified(name)
        )));
    }
    Ok(())
}

pub(super) fn compatible_foreign_types(source: &str, target: &str) -> bool {
    source == target
        || (source.starts_with("varchar(") && target.starts_with("varchar("))
        || (source.starts_with("char(") && target.starts_with("char("))
        || (source.starts_with("varbinary(") && target.starts_with("varbinary("))
}

fn has_reference_index(table: &Table, keys: &[String]) -> bool {
    table.constraints.iter().any(|constraint| {
        matches!(&constraint.kind, ConstraintKind::PrimaryKey(columns) if keys.len() <= columns.len()
            && keys.iter().zip(columns).all(|(key, column)| same_identifier(key, column)))
    }) || table.indexes.iter().any(|index| {
        keys.len() <= index.columns.len()
            && !index.columns.iter().any(|key| {
                table.columns.iter().any(|column| {
                    column.name == key.name && is_large_object(&column.data_type)
                })
            })
            && keys.iter().zip(&index.columns).all(|(key, column)| {
                !column.descending && same_identifier(key, &column.name)
            })
    })
}

fn same_identifier(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

pub(super) fn valid_identifier(identifier: &str) -> bool {
    (1..=64).contains(&identifier.chars().count())
        && !identifier.ends_with(' ')
        && identifier.chars().all(|ch| ch != '\0' && ch <= '\u{ffff}')
}

fn validate_identifier(identifier: &str) -> Result<(), Error> {
    if valid_identifier(identifier) {
        Ok(())
    } else {
        Err(Error::InvalidSchema(format!(
            "invalid MariaDB identifier {identifier:?}"
        )))
    }
}

fn validate_relation_identifier(identifier: &str) -> Result<(), Error> {
    validate_identifier(identifier)?;
    if identifier.contains(['.', '/', '\\']) {
        return Err(Error::InvalidSchema(format!(
            "invalid MariaDB database or table name {identifier:?}"
        )));
    }
    Ok(())
}

pub(super) fn quote_identifier(identifier: &str) -> String {
    format!("`{}`", identifier.replace('`', "``"))
}

pub(super) fn qualified(name: &QualifiedName) -> String {
    format!(
        "{}.{}",
        quote_identifier(&name.schema),
        quote_identifier(&name.name)
    )
}

pub(super) fn column_definition(column: &Column) -> String {
    let mut sql = format!("{} {}", quote_identifier(&column.name), column.data_type);
    sql.push_str(if column.nullable {
        " NULL"
    } else {
        " NOT NULL"
    });
    if let Some(default) = &column.default {
        write!(sql, " DEFAULT {default}").unwrap();
    }
    if column.generation != Generation::None {
        sql.push_str(" AUTO_INCREMENT");
    }
    sql
}

pub(super) fn constraint_definition(constraint: &Constraint) -> String {
    let mut sql = String::new();
    if let Some(name) = &constraint.name {
        write!(sql, "CONSTRAINT {} ", quote_identifier(name)).unwrap();
    }
    match &constraint.kind {
        ConstraintKind::PrimaryKey(columns) => {
            sql.push_str("PRIMARY KEY ");
            write_columns(&mut sql, columns);
        }
        ConstraintKind::Unique(columns) => {
            sql.push_str("UNIQUE ");
            write_columns(&mut sql, columns);
        }
        ConstraintKind::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            on_update,
            on_delete,
        } => {
            sql.push_str("FOREIGN KEY ");
            write_columns(&mut sql, columns);
            write!(sql, " REFERENCES {} ", qualified(referenced_table)).unwrap();
            write_columns(&mut sql, referenced_columns);
            write_action(&mut sql, "UPDATE", *on_update);
            write_action(&mut sql, "DELETE", *on_delete);
        }
    }
    sql
}

pub(super) fn index_definition(index: &Index) -> String {
    let mut sql = String::new();
    if index.unique {
        sql.push_str("UNIQUE ");
    }
    write!(sql, "INDEX {}", quote_identifier(&index.name)).unwrap();
    // MariaDB's automatic HASH fallback ignores key ordering.
    if index.unique && index.columns.iter().any(|column| column.descending) {
        sql.push_str(" USING BTREE");
    }
    sql.push(' ');
    write_index_columns(&mut sql, &index.columns);
    sql
}

pub(super) fn create_table(name: &QualifiedName, table: &Table) -> String {
    let mut sql = format!("CREATE TABLE {} (", qualified(name));
    for (position, column) in table.columns.iter().enumerate() {
        if position != 0 {
            sql.push_str(", ");
        }
        sql.push_str(&column_definition(column));
    }
    for constraint in &table.constraints {
        if !matches!(constraint.kind, ConstraintKind::ForeignKey { .. }) {
            write!(sql, ", {}", constraint_definition(constraint)).unwrap();
        }
    }
    for index in &table.indexes {
        write!(sql, ", {}", index_definition(index)).unwrap();
    }
    sql.push_str(") ENGINE=InnoDB");
    sql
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

fn write_index_columns(sql: &mut String, columns: &[IndexColumn]) {
    sql.push('(');
    for (position, column) in columns.iter().enumerate() {
        if position != 0 {
            sql.push_str(", ");
        }
        sql.push_str(&quote_identifier(&column.name));
        if column.descending {
            sql.push_str(" DESC");
        }
    }
    sql.push(')');
}

fn write_action(sql: &mut String, event: &str, action: ForeignKeyAction) {
    let action = match action {
        ForeignKeyAction::NoAction | ForeignKeyAction::Restrict => return,
        ForeignKeyAction::Cascade => "CASCADE",
        ForeignKeyAction::SetNull => "SET NULL",
        ForeignKeyAction::SetDefault => unreachable!(),
    };
    write!(sql, " ON {event} {action}").unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::parser::parse;

    #[test]
    fn projects_postgres_to_catalog_types_and_renders_compound_ddl() {
        let source = parse(
            r#"
            CREATE SCHEMA public;
            CREATE TABLE accounts (
                id BIGSERIAL PRIMARY KEY,
                name TEXT NOT NULL UNIQUE,
                enabled BOOLEAN DEFAULT TRUE,
                balance NUMERIC(8,2) DEFAULT 10.20,
                created TIMESTAMPTZ DEFAULT CURRENT_TIMESTAMP,
                updated TIMESTAMP(3) DEFAULT now(),
                metadata BYTEA,
                identifier UUID
            );
            CREATE TABLE invoices (
                id INT PRIMARY KEY,
                account_id BIGINT CONSTRAINT fk_account REFERENCES public.accounts (id)
                    ON DELETE CASCADE ON UPDATE RESTRICT
            );
            "#,
        )
        .unwrap();
        let schema = project_postgres(source, "billing", &MariaDbOptions::default()).unwrap();
        let accounts = QualifiedName {
            schema: "billing".into(),
            name: "accounts".into(),
        };
        let invoices = QualifiedName {
            schema: "billing".into(),
            name: "invoices".into(),
        };
        assert!(schema.schemas.contains("billing"));
        assert_eq!(
            create_table(&accounts, &schema.tables[&accounts]),
            "CREATE TABLE `billing`.`accounts` (`id` bigint NOT NULL AUTO_INCREMENT, \
             `name` longtext NOT NULL, `enabled` tinyint NULL DEFAULT 1, \
             `balance` decimal(8,2) NULL DEFAULT 10.2, \
             `created` timestamp(6) NULL DEFAULT CURRENT_TIMESTAMP(6), \
             `updated` datetime(3) NULL DEFAULT CURRENT_TIMESTAMP(3), \
             `metadata` longblob NULL, `identifier` uuid NULL, \
             PRIMARY KEY (`id`), UNIQUE INDEX `name` (`name`)) ENGINE=InnoDB"
        );
        assert_eq!(
            constraint_definition(&schema.tables[&invoices].constraints[1]),
            "CONSTRAINT `fk_account` FOREIGN KEY (`account_id`) REFERENCES `billing`.`accounts` (`id`) ON DELETE CASCADE"
        );
    }

    #[test]
    fn projects_bounded_numeric_and_temporal_defaults() {
        let source = parse(
            "CREATE TABLE example (
                balance NUMERIC DEFAULT 12.34,
                settled DATE DEFAULT CURRENT_DATE,
                recorded TIME DEFAULT LOCALTIME,
                posted TIME(0) DEFAULT CURRENT_TIME
            )",
        )
        .unwrap();
        let options = MariaDbOptions {
            unbounded_numeric: MariaDbUnboundedNumeric::Decimal {
                precision: 12,
                scale: 4,
            },
            ..MariaDbOptions::default()
        };
        let schema = project_postgres(source, "billing", &options).unwrap();
        let (name, table) = schema.tables.first_key_value().unwrap();
        assert_eq!(
            create_table(name, table),
            "CREATE TABLE `billing`.`example` (`balance` decimal(12,4) NULL DEFAULT 12.34, \
             `settled` date NULL DEFAULT CURRENT_DATE, `recorded` time(6) NULL DEFAULT CURRENT_TIME(6), \
             `posted` time NULL DEFAULT CURRENT_TIME) ENGINE=InnoDB"
        );
    }

    #[test]
    fn strict_options_reject_loss_of_source_behavior() {
        use crate::MariaDbTimestampWithTimeZone;

        let options = MariaDbOptions {
            identity_always: IdentityAlways::Reject,
            timestamp_with_time_zone: MariaDbTimestampWithTimeZone::Reject,
            index_null_ordering: IndexNullOrdering::RejectDifferences,
            unbounded_numeric: MariaDbUnboundedNumeric::Decimal {
                precision: 1,
                scale: 2,
            },
        };
        for (sql, context) in [
            (
                "CREATE TABLE example (id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY)",
                "GENERATED ALWAYS",
            ),
            ("CREATE TABLE example (seen TIMESTAMPTZ)", "with time zone"),
            (
                "CREATE TABLE example (seen TIMESTAMPTZ(3))",
                "with time zone",
            ),
            (
                "CREATE TABLE example (id INT); CREATE INDEX sort_id ON example (id DESC)",
                "orders NULL values differently",
            ),
            ("CREATE TABLE example (balance NUMERIC)", "DECIMAL(1,2)"),
        ] {
            let error = project_postgres(parse(sql).unwrap(), "billing", &options).unwrap_err();
            assert!(error.to_string().contains(context), "{error}");
        }

        let supported = parse(
            "CREATE TABLE example (id INT PRIMARY KEY, value INT);
             CREATE INDEX sort_values ON example (id DESC, value NULLS FIRST)",
        )
        .unwrap();
        project_postgres(supported, "billing", &options).unwrap();
    }

    #[test]
    fn rejects_unavailable_mappings_and_foreign_key_definitions() {
        for unsupported in [
            "CREATE TABLE example (id NUMERIC)",
            "CREATE TABLE example (id NUMERIC(65,39))",
            "CREATE TABLE example (id INTEGER[])",
            "CREATE TABLE example (id SERIAL UNIQUE)",
            "CREATE TABLE another.example (id INT)",
            "CREATE TABLE example (id TEXT PRIMARY KEY)",
            "CREATE TABLE example (id INT REFERENCES example (id) ON DELETE SET DEFAULT)",
            "CREATE TABLE example (id INT NOT NULL REFERENCES example (id) ON DELETE SET NULL)",
            "CREATE TABLE example (id INT REFERENCES example (id))",
        ] {
            assert!(
                project_postgres(
                    parse(unsupported).unwrap(),
                    "billing",
                    &MariaDbOptions::default()
                )
                .is_err(),
                "{unsupported}"
            );
        }
    }
}
