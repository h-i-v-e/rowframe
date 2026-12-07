//! Declarative migrations and result inference for PostgreSQL.

pub(crate) mod advanced_indexes;
pub(crate) mod checks;
pub(crate) mod objects;
pub(crate) mod parser;
pub(crate) mod sql;
pub(crate) mod types;

#[cfg(feature = "postgres")]
mod adapter;
#[cfg(feature = "postgres")]
mod catalog;
#[cfg(feature = "postgres-exceptions")]
mod exceptions;
#[cfg(feature = "postgres")]
mod migration_plan;
#[cfg(feature = "postgres")]
mod planner;
#[cfg(feature = "postgres-catalog")]
pub(crate) mod query_catalog;
#[cfg(feature = "postgres")]
mod type_migration;

#[cfg(feature = "postgres")]
pub(crate) use adapter::validate_schema;
#[cfg(all(feature = "postgres", feature = "query-analysis"))]
pub use adapter::{describe_query, infer_columns, infer_columns_with_options};
#[cfg(feature = "postgres")]
pub use adapter::{migrate, migrate_schema, migrate_with_options, plan, plan_schema};
#[cfg(feature = "postgres-exceptions")]
pub use exceptions::{
    ExceptionAction, ExceptionDisposition, ExceptionMigrationReport, ExceptionMode,
    ExceptionOptions, ExceptionPhase, ExceptionRecord, ExceptionScope, MigrationException,
    exception_history, migrate_with_exceptions,
};
#[cfg(feature = "postgres")]
pub use migration_plan::{
    DeferredPostgresObject, PostgresImplicitDrop, PostgresMigrationOperation,
    PostgresMigrationOperationKind, PostgresMigrationPlan,
};
#[cfg(feature = "postgres-catalog")]
pub use query_catalog::export_query_catalog;

#[cfg(feature = "postgres")]
fn database_error(operation: &str, source: ::postgres::Error) -> crate::Error {
    crate::Error::Database {
        operation: operation.to_owned(),
        source,
    }
}
