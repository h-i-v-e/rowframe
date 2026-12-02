//! A reusable desired schema and validation for individual database targets.

use std::collections::{BTreeMap, BTreeSet};

use crate::{Error, MigrationOptions, model};

pub use crate::model::{
    Constraint, ConstraintKind, ForeignKeyAction, Generation, Index, IndexColumn, QualifiedName,
};
pub use types::{ColumnType, DefaultValue, IntegerWidth};

#[cfg(feature = "mariadb")]
mod mariadb;
#[cfg(feature = "sqlite")]
mod sqlite;
mod types;

/// Dialect in which a desired schema is written.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dialect {
    /// PostgreSQL DDL.
    Postgres,
    /// SQLite DDL.
    Sqlite,
    /// MariaDB DDL.
    MariaDb,
}

/// Target against which to check a desired schema without modifying a live database.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target<'a> {
    /// PostgreSQL.
    Postgres,
    /// SQLite's `main` database.
    Sqlite,
    /// An existing MariaDB database name, used to resolve the logical namespace.
    MariaDb { database: &'a str },
}

/// Parsed desired schema that can be reused across migration targets.
#[derive(Debug)]
pub struct Schema {
    dialect: Dialect,
    logical: Result<LogicalSchema, Error>,
    #[cfg(any(feature = "sqlite", feature = "mariadb"))]
    native: NativeSchema,
}

#[derive(Debug)]
struct LogicalSchema {
    namespaces: BTreeSet<String>,
    tables: BTreeMap<QualifiedName, Table>,
}

#[derive(Debug)]
enum NativeSchema {
    Postgres,
    #[cfg(feature = "sqlite")]
    Sqlite(Vec<String>),
    #[cfg(feature = "mariadb")]
    MariaDb(model::Schema),
}

/// Typed desired table in the shared model.
#[derive(Debug, Eq, PartialEq)]
pub struct Table {
    /// Declared columns in order.
    pub columns: Vec<Column>,
    /// Primary, unique and foreign keys.
    pub constraints: Vec<Constraint>,
    /// Declared indexes.
    pub indexes: Vec<Index>,
}

/// Typed desired column in the shared model.
#[derive(Debug, Eq, PartialEq)]
pub struct Column {
    /// Logical column name.
    pub name: String,
    /// Logical data type.
    pub data_type: ColumnType,
    /// Whether the column accepts NULL.
    pub nullable: bool,
    /// Desired default or implicit NULL when absent.
    pub default: Option<DefaultValue>,
    /// Value generation defined by the source schema.
    pub generation: Generation,
}

impl Schema {
    /// Parse a schema using the given source dialect.
    ///
    /// Native declarations can be retained for their own engine even when
    /// an equivalent shared definition is unavailable.
    pub fn parse(sql: &str, dialect: Dialect) -> Result<Self, Error> {
        let (native, logical) = match dialect {
            Dialect::Postgres => (NativeSchema::Postgres, crate::postgres::parser::parse(sql)),
            #[cfg(feature = "sqlite")]
            Dialect::Sqlite => {
                let (definitions, logical) = sqlite::parse(sql)?;
                (NativeSchema::Sqlite(definitions), logical)
            }
            #[cfg(not(feature = "sqlite"))]
            Dialect::Sqlite => return Err(Error::FeatureDisabled { feature: "sqlite" }),
            #[cfg(feature = "mariadb")]
            Dialect::MariaDb => {
                let (physical, logical) = mariadb::parse(sql)?;
                (NativeSchema::MariaDb(physical), logical)
            }
            #[cfg(not(feature = "mariadb"))]
            Dialect::MariaDb => return Err(Error::FeatureDisabled { feature: "mariadb" }),
        };
        let logical = match logical {
            Ok(logical) => Ok(LogicalSchema::from_model(logical)),
            Err(error @ Error::Unsupported(_)) if dialect != Dialect::Postgres => Err(error),
            Err(error) => return Err(error),
        };
        #[cfg(not(any(feature = "sqlite", feature = "mariadb")))]
        let _ = native;

        Ok(Self {
            dialect,
            logical,
            #[cfg(any(feature = "sqlite", feature = "mariadb"))]
            native,
        })
    }

    /// Dialect in which this schema was declared.
    pub fn source_dialect(&self) -> Dialect {
        self.dialect
    }

    /// Tables in the shared model, with logical column types and defaults.
    pub fn tables(&self) -> Result<&BTreeMap<QualifiedName, Table>, Error> {
        Ok(&self.logical()?.tables)
    }

    /// Namespaces explicitly declared in the shared model.
    pub fn managed_namespaces(&self) -> Result<&BTreeSet<String>, Error> {
        Ok(&self.logical()?.namespaces)
    }

    /// Check target representations before applying any migrations.
    ///
    /// Live catalog, existing rows, permissions, and session compatibility are
    /// checked separately when applying the migration.
    pub fn validate_for(
        &self,
        targets: &[Target<'_>],
        options: &MigrationOptions,
    ) -> Result<(), Error> {
        #[cfg(not(any(feature = "sqlite", feature = "mariadb")))]
        let _ = options;
        for &target in targets {
            let result: Result<(), Error> = match target {
                #[cfg(feature = "postgres")]
                Target::Postgres => crate::postgres::validate_schema(self),
                #[cfg(not(feature = "postgres"))]
                Target::Postgres => Err(Error::FeatureDisabled {
                    feature: "postgres",
                }),
                #[cfg(feature = "sqlite")]
                Target::Sqlite => crate::sqlite::prepare_schema(self, &options.sqlite).map(drop),
                #[cfg(not(feature = "sqlite"))]
                Target::Sqlite => Err(Error::FeatureDisabled { feature: "sqlite" }),
                #[cfg(feature = "mariadb")]
                Target::MariaDb { database } => {
                    crate::mariadb::prepare_schema(self, database, false, &options.mariadb)
                        .map(drop)
                }
                #[cfg(not(feature = "mariadb"))]
                Target::MariaDb { .. } => Err(Error::FeatureDisabled { feature: "mariadb" }),
            };
            if let Err(error) = result {
                return Err(Error::TargetValidation {
                    target: target.name().into(),
                    source: Box::new(error),
                });
            }
        }
        Ok(())
    }

    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
    pub(crate) fn postgres_model(&self) -> Result<model::Schema, Error> {
        Ok(self.logical()?.to_model())
    }

    #[cfg(feature = "sqlite")]
    pub(crate) fn native_sqlite(&self) -> Option<&[String]> {
        if let NativeSchema::Sqlite(definitions) = &self.native {
            Some(definitions)
        } else {
            None
        }
    }

    #[cfg(feature = "mariadb")]
    pub(crate) fn native_mariadb(&self) -> Option<&model::Schema> {
        if let NativeSchema::MariaDb(model) = &self.native {
            Some(model)
        } else {
            None
        }
    }

    fn logical(&self) -> Result<&LogicalSchema, Error> {
        self.logical.as_ref().map_err(|error| match error {
            Error::Unsupported(message) => Error::Unsupported(message.clone()),
            error => Error::Unsupported(error.to_string()),
        })
    }
}

impl Target<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL",
            Self::Sqlite => "SQLite",
            Self::MariaDb { .. } => "MariaDB",
        }
    }
}

#[cfg(all(
    test,
    not(all(feature = "postgres", feature = "sqlite", feature = "mariadb"))
))]
mod feature_tests {
    use super::*;

    #[test]
    fn postgres_ddl_is_available_and_disabled_targets_report_their_features() {
        let schema = Schema::parse("CREATE TABLE item (id integer)", Dialect::Postgres).unwrap();
        assert_eq!(schema.tables().unwrap().len(), 1);

        let unavailable = [
            #[cfg(not(feature = "postgres"))]
            (Target::Postgres, "postgres"),
            #[cfg(not(feature = "sqlite"))]
            (Target::Sqlite, "sqlite"),
            #[cfg(not(feature = "mariadb"))]
            (Target::MariaDb { database: "app" }, "mariadb"),
        ];
        for (target, expected) in unavailable {
            let error = schema
                .validate_for(&[target], &MigrationOptions::default())
                .unwrap_err();
            assert!(matches!(error, Error::TargetValidation { source, .. }
                if matches!(*source, Error::FeatureDisabled { feature } if feature == expected)));
        }
    }
}

impl LogicalSchema {
    fn from_model(source: model::Schema) -> Self {
        Self {
            namespaces: source.schemas,
            tables: source
                .tables
                .into_iter()
                .map(|(name, table)| {
                    let columns = table
                        .columns
                        .into_iter()
                        .map(|column| Column {
                            name: column.name,
                            data_type: ColumnType::from_postgres(column.data_type),
                            nullable: column.nullable,
                            default: column.default.map(DefaultValue::from_postgres),
                            generation: column.generation,
                        })
                        .collect();
                    let table = Table {
                        columns,
                        constraints: table.constraints,
                        indexes: table.indexes,
                    };
                    (name, table)
                })
                .collect(),
        }
    }

    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
    fn to_model(&self) -> model::Schema {
        model::Schema {
            schemas: self.namespaces.clone(),
            tables: self
                .tables
                .iter()
                .map(|(name, table)| {
                    let columns = table
                        .columns
                        .iter()
                        .map(|column| model::Column {
                            name: column.name.clone(),
                            data_type: column.data_type.postgres_sql(),
                            nullable: column.nullable,
                            default: column.default.as_ref().map(DefaultValue::postgres_sql),
                            generation: column.generation,
                        })
                        .collect();
                    let table = model::Table {
                        columns,
                        constraints: table.constraints.clone(),
                        indexes: table.indexes.clone(),
                        unsupported: Vec::new(),
                    };
                    (name.clone(), table)
                })
                .collect(),
        }
    }
}
