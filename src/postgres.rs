//! Plan and apply PostgreSQL migrations or analyze SQL offline.
//!
//! ## Live migrations
//!
//! With the `postgres` feature, `plan` previews declarative changes in a
//! read-only transaction. Use `migrate` for a PostgreSQL declaration or
//! `migrate_schema` to reuse a parsed [`crate::Schema`]. Pass an idle client.
//! The adapter owns its transaction and coordinates cooperating migrations
//! with an advisory lock. A preview is a snapshot. Use
//! `migrate_schema_with_policy` to inspect the plan under the apply locks.
//!
//! The `postgres-exceptions` feature adds a versioned ledger for changes
//! that need explicit SQL, such as a data backfill between schema phases.
//!
//! ## Offline analysis
//!
//! Enable `postgres-offline` to describe queries without a driver, or enable
//! `query-analysis` alongside `postgres`. Pass DDL or a saved catalog to
//! `describe_query` to inspect the output types, parameters and row bound.
//! Choose `ParsedQuery` when the same SQL must be checked against several
//! schemas. Only exporting a live snapshot requires `postgres-catalog`.

pub(crate) mod advanced_indexes;
pub(crate) mod checks;
pub(crate) mod objects;
pub(crate) mod parser;
pub(crate) mod sql;
pub(crate) mod types;

#[cfg(feature = "postgres")]
mod adapter;
#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]
mod analysis;
#[cfg(feature = "postgres")]
mod catalog;
#[cfg(feature = "postgres-exceptions")]
mod exceptions;
#[cfg(feature = "postgres")]
mod migration_plan;
#[cfg(feature = "postgres")]
mod planner;
#[cfg(feature = "postgres-offline")]
pub(crate) mod query_catalog;
#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]
pub(crate) mod query_routines;
#[cfg(feature = "postgres")]
mod type_migration;

#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]
pub use crate::query::ParsedQuery;
#[cfg(feature = "postgres")]
pub(crate) use adapter::validate_schema;
#[cfg(feature = "postgres")]
pub use adapter::{
    migrate, migrate_schema, migrate_schema_with_policy, migrate_with_options, plan, plan_schema,
};
#[cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]
pub use analysis::{describe_query, infer_columns, infer_columns_with_options};
#[cfg(feature = "postgres-exceptions")]
pub use exceptions::{
    ExceptionAction, ExceptionDisposition, ExceptionMigrationReport, ExceptionMode,
    ExceptionOptions, ExceptionPhase, ExceptionRecord, ExceptionScope, MigrationException,
    exception_history, migrate_with_exceptions, migrate_with_exceptions_and_policy,
};
#[cfg(feature = "postgres")]
pub use migration_plan::{
    DeferredPostgresObject, PostgresImplicitDrop, PostgresMigrationAction,
    PostgresMigrationOperation, PostgresMigrationOperationKind, PostgresMigrationPhase,
    PostgresMigrationPlan, PostgresMigrationTable, PostgresMigrationTarget,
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
