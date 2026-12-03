use crate::Error;
use crate::mariadb::native;
use crate::model::{Column, Constraint, ConstraintKind, Generation, QualifiedName, Schema, Table};
use crate::postgres::sql::canonical_default;

pub(super) type Parsed = (
    Schema,
    Vec<native::programs::Program>,
    Result<Schema, Error>,
);

pub(super) fn parse(sql: &str) -> Result<Parsed, Error> {
    let (physical, programs) = native::parse_unbound(sql)?;
    let portable = project(&physical);
    Ok((physical, programs, portable))
}

fn project(physical: &Schema) -> Result<Schema, Error> {
    let database = physical
        .schemas
        .first()
        .map(String::as_str)
        .or_else(|| {
            physical
                .tables
                .first_key_value()
                .map(|(name, _)| name.schema.as_str())
        })
        .unwrap_or("public");
    let mut portable = physical.clone();
    native::validate_unbound(&mut portable, database)?;

    for (name, table) in &mut portable.tables {
        let source = &physical.tables[name];
        for (column, original) in table.columns.iter_mut().zip(&source.columns) {
            project_column(name, column, &original.data_type)?;
        }
        restore_constraints(table, source);
        for constraint in &mut table.constraints {
            project_reference(physical, constraint)?;
        }
    }
    native::retarget_database(&mut portable, "public");
    Ok(portable)
}

fn project_column(table: &QualifiedName, column: &mut Column, original: &str) -> Result<(), Error> {
    let data_type = portable_type(&column.data_type, original).ok_or_else(|| {
        Error::Unsupported(format!(
            "MariaDB type {original} on {}.{}.{} has no portable mapping",
            table.schema, table.name, column.name
        ))
    })?;
    if data_type == "boolean" && column.generation != Generation::None {
        return Err(Error::Unsupported(format!(
            "MariaDB AUTO_INCREMENT on boolean column {}.{}.{} has no portable mapping",
            table.schema, table.name, column.name
        )));
    }
    if let Some(default) = &column.default {
        if default.starts_with("CURRENT_TIMESTAMP(") {
            return Err(Error::Unsupported(format!(
                "MariaDB fractional timestamp default on {}.{}.{} has no portable mapping",
                table.schema, table.name, column.name
            )));
        }
        column.default = portable_default(default, &data_type).ok_or_else(|| {
            Error::Unsupported(format!(
                "MariaDB default on {}.{}.{} has no portable mapping",
                table.schema, table.name, column.name
            ))
        })?;
    }
    column.data_type = data_type;
    Ok(())
}

fn portable_type(native: &str, original: &str) -> Option<String> {
    let mapped = match native {
        "tinyint"
            if original.eq_ignore_ascii_case("bool")
                || original.eq_ignore_ascii_case("boolean") =>
        {
            "boolean"
        }
        "int" => "integer",
        "smallint" | "bigint" | "date" | "uuid" => native,
        "float" => "real",
        "double" => "double precision",
        "tinytext" | "text" | "mediumtext" | "longtext" => "text",
        "tinyblob" | "blob" | "mediumblob" | "longblob" => "bytea",
        "datetime" => "timestamp(0) without time zone",
        "timestamp" => "timestamp(0) with time zone",
        native if native.starts_with("datetime(") => {
            return Some(format!(
                "timestamp{} without time zone",
                &native["datetime".len()..]
            ));
        }
        native if native.starts_with("timestamp(") => {
            return Some(format!("{native} with time zone"));
        }
        native if native.starts_with("char(") => {
            return Some(format!("character{}", &native["char".len()..]));
        }
        native if native.starts_with("varchar(") => {
            return Some(format!("character varying{}", &native["varchar".len()..]));
        }
        native if native.starts_with("decimal(") && !native.ends_with(" unsigned") => {
            return Some(format!("numeric{}", &native["decimal".len()..]));
        }
        _ => return None,
    };
    Some(mapped.to_owned())
}

fn portable_default(default: &str, data_type: &str) -> Option<Option<String>> {
    let default = match (data_type, default) {
        ("boolean", "0") => "FALSE",
        ("boolean", "1") => "TRUE",
        (_, default) => default,
    };
    canonical_default(default, data_type)
}

fn restore_constraints(table: &mut Table, source: &Table) {
    // Native reconciliation treats UNIQUE constraints as indexes because MariaDB's
    // catalog does. Retain the source's declaration form for other engines.
    let mut normalized = std::mem::take(&mut table.constraints).into_iter();
    let mut unique_indexes = table.indexes.drain(source.indexes.len()..);
    table.constraints = source
        .constraints
        .iter()
        .map(|source| {
            if matches!(source.kind, ConstraintKind::Unique(_)) {
                let index = unique_indexes.next().expect("normalized unique key");
                Constraint {
                    name: source.name.clone(),
                    kind: ConstraintKind::Unique(
                        index
                            .columns
                            .into_iter()
                            .map(|column| column.name)
                            .collect(),
                    ),
                }
            } else {
                let mut constraint = normalized.next().expect("normalized constraint");
                if matches!(constraint.kind, ConstraintKind::PrimaryKey(_)) {
                    constraint.name.clone_from(&source.name);
                }
                constraint
            }
        })
        .collect();
}

fn project_reference(schema: &Schema, constraint: &mut Constraint) -> Result<(), Error> {
    let ConstraintKind::ForeignKey {
        referenced_table,
        referenced_columns,
        ..
    } = &mut constraint.kind
    else {
        return Ok(());
    };
    let Some(target) = schema.tables.get(referenced_table) else {
        return Ok(());
    };
    if !has_unique_reference(target, referenced_columns) {
        return Err(Error::Unsupported(format!(
            "MariaDB foreign key references columns without a portable unique key on {}.{}",
            referenced_table.schema, referenced_table.name
        )));
    }

    // MariaDB column references are case-insensitive, including quoted names.
    for reference in referenced_columns {
        let column = target
            .columns
            .iter()
            .find(|column| same_identifier(&column.name, reference))
            .expect("validated referenced column");
        if *reference != column.name {
            reference.clone_from(&column.name);
        }
    }
    Ok(())
}

fn has_unique_reference(table: &Table, columns: &[String]) -> bool {
    table.constraints.iter().any(|constraint| {
        matches!(&constraint.kind, ConstraintKind::PrimaryKey(key) | ConstraintKind::Unique(key)
            if key.len() == columns.len()
                && key.iter().zip(columns).all(|(key, column)| same_identifier(key, column)))
    }) || table.indexes.iter().any(|index| {
        index.unique
            && index.columns.len() == columns.len()
            && index
                .columns
                .iter()
                .zip(columns)
                .all(|(key, column)| same_identifier(&key.name, column))
    })
}

fn same_identifier(left: &str, right: &str) -> bool {
    left == right || left.to_lowercase() == right.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintains_native_scope_and_projects_one_logical_namespace() {
        let (physical, _, portable) = parse(
            r#"
            CREATE INDEX ix_note ON Orders (note DESC);
            CREATE TABLE source_db.Accounts (
                ID BIGINT AUTO_INCREMENT PRIMARY KEY,
                account_number VARCHAR(12) CONSTRAINT uq_account_number UNIQUE,
                active BOOL DEFAULT 1,
                opened DATETIME(2),
                changed TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE Orders (
                order_id INT PRIMARY KEY,
                note VARCHAR(100) DEFAULT 'customer\'s order',
                account_id BIGINT REFERENCES Accounts (id) ON DELETE CASCADE
            );
            CREATE DATABASE source_db;
            "#,
        )
        .unwrap();
        assert!(physical.schemas.contains("source_db"));
        assert!(
            physical
                .tables
                .keys()
                .all(|name| name.schema == "source_db")
        );

        let portable = portable.unwrap();
        assert!(portable.schemas.contains("public"));
        let account = &portable.tables[&QualifiedName {
            schema: "public".into(),
            name: "Accounts".into(),
        }];
        assert_eq!(account.columns[0].generation, Generation::IdentityByDefault);
        assert!(!account.columns[0].nullable);
        assert_eq!(account.columns[1].data_type, "character varying(12)");
        assert_eq!(account.columns[2].data_type, "boolean");
        assert_eq!(account.columns[2].default.as_deref(), Some("TRUE"));
        assert_eq!(
            account.columns[3].data_type,
            "timestamp(2) without time zone"
        );
        assert_eq!(account.columns[3].default, None);
        assert_eq!(account.columns[4].data_type, "timestamp(0) with time zone");
        assert_eq!(
            account.columns[4].default.as_deref(),
            Some("CURRENT_TIMESTAMP")
        );
        assert_eq!(
            account.constraints[1].name.as_deref(),
            Some("uq_account_number")
        );
        assert!(matches!(
            account.constraints[1].kind,
            ConstraintKind::Unique(_)
        ));

        let order = &portable.tables[&QualifiedName {
            schema: "public".into(),
            name: "Orders".into(),
        }];
        assert_eq!(
            order.columns[1].default.as_deref(),
            Some("'customer''s order'")
        );
        assert!(order.indexes[0].columns[0].descending);
        assert!(!order.indexes[0].columns[0].nulls_first);
        assert!(matches!(
            &order.constraints[1].kind,
            ConstraintKind::ForeignKey { referenced_table, referenced_columns, .. }
                if referenced_table.schema == "public"
                    && referenced_table.name == "Accounts"
                    && referenced_columns == &["ID".to_owned()]
        ));
    }

    #[test]
    fn retains_native_only_definitions_without_portable_weakening() {
        for sql in [
            "CREATE TABLE items (id INT UNSIGNED PRIMARY KEY)",
            "CREATE TABLE items (duration TIME(2))",
            "CREATE TABLE items (value MEDIUMINT)",
            "CREATE TABLE items (chosen BOOL DEFAULT 2)",
            "CREATE TABLE items (data VARBINARY(30))",
            "CREATE TABLE items (recorded DATETIME(2) DEFAULT CURRENT_TIMESTAMP(2))",
            "CREATE TABLE items (recorded DATETIME(2) DEFAULT CURRENT_TIMESTAMP(1))",
            "CREATE TABLE items (id INT, KEY items_id(id)); \
             CREATE TABLE refs (id INT REFERENCES items(id))",
        ] {
            let (physical, _, portable) = parse(sql).unwrap();
            assert!(!physical.tables.is_empty());
            assert!(matches!(portable, Err(Error::Unsupported(_))), "{sql}");
        }
        assert!(matches!(
            parse("CREATE TABLE a.Account (id INT); CREATE TABLE b.Team (id INT)"),
            Err(Error::Unsupported(_))
        ));
    }
}
