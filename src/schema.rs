//! Inspect declarations and check their representation on each target.
//!
//! [`Schema::parse`] takes the dialect of the input. [`Schema::validate_for`] takes
//! the target adapters and the same [`MigrationOptions`] that you plan to apply.
//! This lets one parse serve several deployments. Validation has no connection
//! and cannot detect conflicts with live objects or data.
//!
//! The common model exposes [`Table`], [`Column`] and [`Constraint`] values.
//! A native declaration can be usable by its own adapter even when
//! [`Schema::tables`] cannot represent it in the common model. Query-only
//! PostgreSQL declarations and catalog snapshots also support inspection, but
//! cannot be used as migration input.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]
use crate::postgres::{
    query_routines::{QueryRoutines, RoutineSignature, qualified_type_name},
    types::{CustomTypes, TypeReference},
};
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
    MariaDb {
        /// Name of the target database used to resolve qualified table names.
        database: &'a str,
    },
}

/// Parsed desired schema that can be reused across migration targets.
#[derive(Debug)]
pub struct Schema {
    dialect: Dialect,
    logical: Result<LogicalSchema, Error>,
    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    postgres_queries: QueryRoutines,
    #[cfg(feature = "postgres-offline")]
    postgres_mutation_targets: Option<BTreeSet<QualifiedName>>,
    #[cfg(any(
        feature = "postgres",
        feature = "postgres-offline",
        feature = "sqlite",
        feature = "mariadb"
    ))]
    native: NativeSchema,
}

#[derive(Debug)]
struct LogicalSchema {
    namespaces: BTreeSet<String>,
    tables: BTreeMap<QualifiedName, Table>,
}

#[cfg(any(
    feature = "postgres",
    feature = "postgres-offline",
    feature = "sqlite",
    feature = "mariadb"
))]
#[derive(Debug)]
enum NativeSchema {
    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
    Postgres(crate::postgres::objects::Objects, model::Schema),
    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    PostgresAnalysis(crate::postgres::types::CustomTypes),
    #[cfg(feature = "sqlite")]
    Sqlite(Vec<String>, bool),
    #[cfg(feature = "mariadb")]
    MariaDb(
        model::Schema,
        Vec<crate::mariadb::native::programs::Program>,
    ),
}

/// External type declarations supplied by a PostgreSQL extension for offline query analysis.
#[derive(Clone, Copy, Debug)]
pub struct PostgresExtension<'a> {
    /// Name in CREATE EXTENSION.
    pub name: &'a str,
    /// Where the extension's types are installed when the DDL omits an explicit schema.
    pub default_schema: &'a str,
    /// Whether CREATE EXTENSION must use the default schema.
    pub fixed_schema: bool,
    /// Unqualified type names provided by the extension.
    pub types: &'a [&'a str],
}

/// A PostgreSQL type supplied by the deployment rather than declared by the schema.
#[derive(Clone, Copy, Debug)]
pub struct PostgresExternalType<'a> {
    /// Canonical SQL identity, including the schema.
    pub sql_name: &'a str,
    /// Catalog name of the type without its schema.
    pub name: &'a str,
    /// Extension membership when available from the DDL or catalog.
    pub extension: Option<&'a str>,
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
    ///
    /// Choose [`Dialect::Postgres`] for PostgreSQL input even when the intended
    /// target is SQLite or MariaDB. Parsing does not compare the declaration
    /// with any database. Call [`Self::validate_for`] to check a target.
    ///
    /// # Errors
    ///
    /// Returns [`Error::FeatureDisabled`] for a disabled source parser or a
    /// schema error for invalid or unsupported declarations. Some portability
    /// errors surface later when the shared model is requested.
    pub fn parse(sql: &str, dialect: Dialect) -> Result<Self, Error> {
        match dialect {
            Dialect::Postgres => Self::parse_postgres_with_external_types(sql, &[]),
            #[cfg(feature = "sqlite")]
            Dialect::Sqlite => {
                let (definitions, has_triggers, logical) = sqlite::parse(sql)?;
                Self::parse_native(
                    dialect,
                    NativeSchema::Sqlite(definitions, has_triggers),
                    logical,
                )
            }
            #[cfg(not(feature = "sqlite"))]
            Dialect::Sqlite => Err(Error::FeatureDisabled { feature: "sqlite" }),
            #[cfg(feature = "mariadb")]
            Dialect::MariaDb => {
                let (physical, programs, logical) = mariadb::parse(sql)?;
                Self::parse_native(dialect, NativeSchema::MariaDb(physical, programs), logical)
            }
            #[cfg(not(feature = "mariadb"))]
            Dialect::MariaDb => Err(Error::FeatureDisabled { feature: "mariadb" }),
        }
    }

    #[cfg(any(feature = "sqlite", feature = "mariadb"))]
    fn parse_native(
        dialect: Dialect,
        native: NativeSchema,
        logical: Result<model::Schema, Error>,
    ) -> Result<Self, Error> {
        let logical = match logical {
            Ok(logical) => Ok(LogicalSchema::from_model(&logical)),
            Err(error @ Error::Unsupported(_)) => Err(error),
            Err(error) => return Err(error),
        };
        Ok(Self {
            dialect,
            logical,
            #[cfg(all(
                feature = "query-analysis",
                any(feature = "postgres", feature = "postgres-offline")
            ))]
            postgres_queries: QueryRoutines::default(),
            #[cfg(feature = "postgres-offline")]
            postgres_mutation_targets: None,
            native,
        })
    }

    /// Parse PostgreSQL DDL with additional externally provided types.
    ///
    /// List bare type names, such as `public.geometry`. Unqualified names use
    /// `public`. PostgreSQL column and cast types retain their modifiers.
    /// External types must exist on the target before reconciliation. Declare
    /// managed enum types before their referencing tables in the DDL. An enum
    /// declaration takes precedence over the same name in `types`.
    pub fn parse_postgres_with_external_types(sql: &str, types: &[&str]) -> Result<Self, Error> {
        let (physical, objects) = crate::postgres::parser::parse_analysis(sql, types, &[], false)?;
        #[cfg(not(any(
            feature = "postgres",
            feature = "postgres-offline",
            feature = "sqlite",
            feature = "mariadb"
        )))]
        let _ = objects;
        Ok(Self {
            dialect: Dialect::Postgres,
            logical: Ok(LogicalSchema::from_model(&physical)),
            #[cfg(all(
                feature = "query-analysis",
                any(feature = "postgres", feature = "postgres-offline")
            ))]
            postgres_queries: QueryRoutines::from_ddl(&physical, &objects),
            #[cfg(feature = "postgres-offline")]
            postgres_mutation_targets: None,
            #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
            native: NativeSchema::Postgres(objects, physical),
            #[cfg(all(
                feature = "postgres-offline",
                not(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))
            ))]
            native: NativeSchema::PostgresAnalysis(physical.postgres_types),
        })
    }

    /// Parse PostgreSQL DDL for offline query analysis with known extension types.
    ///
    /// CREATE EXTENSION declarations select the schema for the supplied types. Without
    /// an explicit declaration, the types are available in the extension's default schema.
    /// The resulting schema is analysis-only and cannot be reconciled.
    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub fn parse_postgres_for_queries(
        sql: &str,
        external_types: &[&str],
        extensions: &[PostgresExtension<'_>],
    ) -> Result<Self, Error> {
        let (physical, objects) =
            crate::postgres::parser::parse_analysis(sql, external_types, extensions, true)?;
        let routines = QueryRoutines::from_ddl(&physical, &objects);
        Ok(Self::postgres_analysis(physical, routines))
    }

    /// Load a versioned PostgreSQL catalog snapshot for offline query analysis.
    ///
    /// Use the `postgres-catalog` feature to export snapshots with `postgres::export_query_catalog`.
    /// Snapshot schemas are analysis-only and cannot be reconciled.
    #[cfg(feature = "postgres-offline")]
    pub fn from_postgres_catalog(snapshot: &str) -> Result<Self, Error> {
        let (model, mutation_targets, routines) = crate::postgres::query_catalog::import(snapshot)?;
        let mut schema = Self::postgres_analysis(model, routines);
        schema.postgres_mutation_targets = Some(mutation_targets);
        Ok(schema)
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    fn postgres_analysis(model: model::Schema, postgres_queries: QueryRoutines) -> Self {
        Self {
            dialect: Dialect::Postgres,
            logical: Ok(LogicalSchema::from_model(&model)),
            postgres_queries,
            #[cfg(feature = "postgres-offline")]
            postgres_mutation_targets: None,
            native: NativeSchema::PostgresAnalysis(model.postgres_types),
        }
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) fn postgres_routines(
        &self,
        name: &str,
        schema: Option<&str>,
    ) -> impl Iterator<Item = (&str, &[RoutineSignature])> + use<'_> {
        self.postgres_queries.signatures(name, schema)
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) fn postgres_composite_columns(
        &self,
        data_type: &ColumnType,
    ) -> Option<impl Iterator<Item = (&str, &ColumnType)>> {
        let identity = data_type.postgres_base_type_name()?;
        let composite = self.postgres_queries.composite_columns(identity);
        let table = if composite.is_none() && self.dialect == Dialect::Postgres {
            let name = qualified_type_name(identity)?;
            self.logical.as_ref().ok()?.tables.get(&name)
        } else {
            None
        };
        (composite.is_some() || table.is_some()).then(|| {
            composite
                .into_iter()
                .flatten()
                .map(|column| (column.name.as_str(), &column.data_type))
                .chain(
                    table
                        .into_iter()
                        .flat_map(|table| &table.columns)
                        .map(|column| (column.name.as_str(), &column.data_type)),
                )
        })
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) fn postgres_composite_type(
        &self,
        reference: &TypeReference<'_>,
        schema: &str,
    ) -> Option<ColumnType> {
        self.postgres_queries
            .composite_type(reference, schema, &|name| {
                self.dialect == Dialect::Postgres
                    && self
                        .logical
                        .as_ref()
                        .is_ok_and(|logical| logical.tables.contains_key(name))
            })
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) fn postgres_mutation_target(&self, name: &QualifiedName) -> bool {
        if self.dialect != Dialect::Postgres {
            return false;
        }
        #[cfg(feature = "postgres-offline")]
        if let Some(targets) = &self.postgres_mutation_targets {
            return targets.contains(name);
        }
        #[cfg(not(feature = "postgres-offline"))]
        let _ = name;
        // PostgreSQL DDL analysis accepts ordinary table declarations and rejects rules.
        true
    }

    /// List the named external types available during offline PostgreSQL query analysis.
    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub fn postgres_external_types(&self) -> impl Iterator<Item = PostgresExternalType<'_>> {
        self.postgres_types().externals()
    }

    /// Return the canonical type identity used for a PostgreSQL enum or external type.
    ///
    /// The result uses a schema qualifier, preserves case-sensitive names, and is
    /// suitable for matching a [`ColumnType::PostgresSpecific`] identity after
    /// removing its modifiers with [`ColumnType::postgres_base_type_name`].
    pub fn canonical_postgres_custom_type_name(name: &str) -> Result<String, Error> {
        crate::postgres::types::canonical_external_name(name)
    }

    /// Dialect in which this schema was declared.
    pub fn source_dialect(&self) -> Dialect {
        self.dialect
    }

    /// Tables in the shared model, with logical column types and defaults.
    ///
    /// Use [`QualifiedName`] as the lookup key. The map borrows this schema
    /// and each table preserves the declaration order of its columns.
    ///
    /// # Errors
    ///
    /// Returns an error if a native feature prevents conversion to the shared model.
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
    ///
    /// Targets are checked in slice order. The first failure stops validation.
    /// Use the same storage and conversion options when applying the schema.
    ///
    /// # Errors
    ///
    /// [`Error::TargetValidation`] identifies the failing target and wraps
    /// the underlying cause, including a disabled adapter.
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
        self.require_portable()?;
        #[cfg(all(
            feature = "query-analysis",
            any(feature = "postgres", feature = "postgres-offline")
        ))]
        if matches!(self.native, NativeSchema::PostgresAnalysis(_)) {
            return Err(Error::Unsupported(
                "a PostgreSQL query catalog or DDL analysis schema cannot be reconciled".into(),
            ));
        }
        Ok(self.logical()?.to_model())
    }

    #[cfg(all(
        feature = "query-analysis",
        any(feature = "postgres", feature = "postgres-offline")
    ))]
    pub(crate) fn postgres_types(&self) -> &CustomTypes {
        static EMPTY: CustomTypes = CustomTypes::EMPTY;
        match &self.native {
            #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
            NativeSchema::Postgres(_, model) => &model.postgres_types,
            NativeSchema::PostgresAnalysis(types) => types,
            #[allow(unreachable_patterns)]
            _ => &EMPTY,
        }
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn native_postgres(
        &self,
    ) -> Option<(&model::Schema, &crate::postgres::objects::Objects)> {
        match &self.native {
            NativeSchema::Postgres(objects, model) => Some((model, objects)),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    #[cfg(any(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
    fn require_portable(&self) -> Result<(), Error> {
        let native_objects = match &self.native {
            NativeSchema::Postgres(objects, model) => {
                model.postgres_types.require_portable()?;
                model.check_postgres_table_portability()?;
                !objects.is_empty()
            }
            #[cfg(all(
                feature = "query-analysis",
                any(feature = "postgres", feature = "postgres-offline")
            ))]
            NativeSchema::PostgresAnalysis(_) => false,
            #[cfg(feature = "sqlite")]
            NativeSchema::Sqlite(_, has_triggers) => *has_triggers,
            #[cfg(feature = "mariadb")]
            NativeSchema::MariaDb(_, programs) => !programs.is_empty(),
        };
        if native_objects {
            return Err(Error::Unsupported(
                "native routine and trigger definitions require their source engine".into(),
            ));
        }
        Ok(())
    }

    #[cfg(feature = "sqlite")]
    pub(crate) fn native_sqlite(&self) -> Option<&[String]> {
        if let NativeSchema::Sqlite(definitions, _) = &self.native {
            Some(definitions)
        } else {
            None
        }
    }

    #[cfg(feature = "mariadb")]
    pub(crate) fn native_mariadb(
        &self,
    ) -> Option<(&model::Schema, &[crate::mariadb::native::programs::Program])> {
        if let NativeSchema::MariaDb(model, programs) = &self.native {
            Some((model, programs))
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
    fn from_model(source: &model::Schema) -> Self {
        Self {
            namespaces: source.schemas.clone(),
            tables: source
                .tables
                .iter()
                .map(|(name, table)| {
                    let columns = table
                        .columns
                        .iter()
                        .map(|column| Column {
                            name: column.name.clone(),
                            data_type: ColumnType::from_postgres(
                                source
                                    .postgres_types
                                    .logical_column_type(&column.data_type)
                                    .unwrap_or_else(|| column.data_type.clone()),
                            ),
                            nullable: column.nullable,
                            default: column.default.clone().map(DefaultValue::from_postgres),
                            generation: column.generation,
                        })
                        .collect();
                    let table = Table {
                        columns,
                        constraints: table.constraints.clone(),
                        indexes: table.indexes.clone(),
                    };
                    (name.clone(), table)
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
                        ..model::Table::default()
                    };
                    (name.clone(), table)
                })
                .collect(),
            ..model::Schema::default()
        }
    }
}

#[cfg(all(test, any(feature = "sqlite", feature = "mariadb")))]
mod custom_type_tests {
    use super::*;

    #[test]
    fn rejects_postgres_types_for_other_targets() {
        let sql = "CREATE SCHEMA app; CREATE TYPE app.booking_state AS ENUM ('held');";
        let schema = Schema::parse(sql, Dialect::Postgres).unwrap();
        let external = Schema::parse_postgres_with_external_types(
            "CREATE TABLE booking (id bigint)",
            &["app.booking_state"],
        )
        .unwrap();
        let targets = [
            #[cfg(feature = "sqlite")]
            Target::Sqlite,
            #[cfg(feature = "mariadb")]
            Target::MariaDb { database: "app" },
        ];
        for schema in [schema, external] {
            for target in targets {
                assert!(
                    matches!(schema.validate_for(&[target], &MigrationOptions::default()),
                    Err(Error::TargetValidation { source, .. })
                    if matches!(&*source, Error::Unsupported(message) if message.contains("app.booking_state")))
                );
            }
        }
    }
}
