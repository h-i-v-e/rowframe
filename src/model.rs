use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Schema {
    pub schemas: BTreeSet<String>,
    pub tables: BTreeMap<QualifiedName, Table>,
    pub postgres_types: crate::postgres::types::CustomTypes,
}

#[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb", test))]
impl Schema {
    pub(crate) fn check_postgres_table_portability(&self) -> Result<(), crate::Error> {
        for (name, table) in &self.tables {
            if !table.postgres_checks.is_empty() {
                return Err(crate::Error::Unsupported(format!(
                    "CHECK constraints on {}.{} require a PostgreSQL target",
                    name.schema, name.name
                )));
            }
            if !table.postgres_indexes.is_empty() {
                return Err(crate::Error::Unsupported(format!(
                    "partial and expression indexes on {}.{} require a PostgreSQL target",
                    name.schema, name.name
                )));
            }
            for column in &table.columns {
                if column
                    .default
                    .as_deref()
                    .is_some_and(crate::postgres::sql::requires_postgres)
                {
                    return Err(crate::Error::Unsupported(format!(
                        "the default on {}.{}.{} requires a PostgreSQL target",
                        name.schema, name.name, column.name
                    )));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct QualifiedName {
    pub schema: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Table {
    pub columns: Vec<Column>,
    pub constraints: Vec<Constraint>,
    pub indexes: Vec<Index>,
    pub postgres_checks: Vec<crate::postgres::checks::PostgresCheck>,
    pub postgres_indexes: Vec<crate::postgres::advanced_indexes::PostgresIndex>,
    pub unsupported: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Column {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub generation: Generation,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Generation {
    #[default]
    None,
    Serial,
    IdentityAlways,
    IdentityByDefault,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Constraint {
    pub name: Option<String>,
    pub kind: ConstraintKind,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConstraintKind {
    PrimaryKey(Vec<String>),
    Unique(Vec<String>),
    ForeignKey {
        columns: Vec<String>,
        referenced_table: QualifiedName,
        referenced_columns: Vec<String>,
        on_update: ForeignKeyAction,
        on_delete: ForeignKeyAction,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ForeignKeyAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Index {
    pub name: String,
    pub columns: Vec<IndexColumn>,
    pub unique: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexColumn {
    pub name: String,
    pub descending: bool,
    pub nulls_first: bool,
}
