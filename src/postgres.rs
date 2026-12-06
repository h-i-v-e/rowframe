//! Declarative migrations and result inference for PostgreSQL.

pub(crate) mod objects;
pub(crate) mod parser;
pub(crate) mod sql;

#[cfg(feature = "postgres")]
mod adapter;
#[cfg(feature = "postgres")]
mod catalog;
#[cfg(feature = "postgres")]
mod planner;

#[cfg(feature = "postgres")]
pub(crate) use adapter::validate_schema;
#[cfg(all(feature = "postgres", feature = "query-analysis"))]
pub use adapter::{describe_query, infer_columns, infer_columns_with_options};
#[cfg(feature = "postgres")]
pub use adapter::{migrate, migrate_schema, migrate_with_options};

#[cfg(feature = "postgres")]
fn database_error(operation: &str, source: ::postgres::Error) -> crate::Error {
    crate::Error::Database {
        operation: operation.to_owned(),
        source,
    }
}
