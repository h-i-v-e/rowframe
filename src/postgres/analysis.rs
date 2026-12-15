use crate::{QueryDescription, QueryTypeError, QueryTypeOptions, ResultColumn, Schema, query};

/// Infer a PostgreSQL statement's result column names and types in output order.
///
/// The supplied schema provides relation metadata. Computed result expressions
/// require explicit aliases. The analyzer works without a PostgreSQL connection.
pub fn infer_columns(schema: &Schema, sql: &str) -> Result<Vec<ResultColumn>, QueryTypeError> {
    infer_columns_with_options(schema, sql, &QueryTypeOptions::default())
}

/// Infer PostgreSQL result columns with a search path, parameter hints, or custom signatures.
pub fn infer_columns_with_options(
    schema: &Schema,
    sql: &str,
    options: &QueryTypeOptions,
) -> Result<Vec<ResultColumn>, QueryTypeError> {
    query::infer_postgres(schema, sql, options)
}

/// Describe a PostgreSQL statement's output columns, bind slots, and row bound.
///
/// The description includes each bind slot type resolved during analysis.
/// Column nullability is conservative. As with [`infer_columns_with_options`],
/// computed expressions require aliases and analysis uses the supplied schema
/// without connecting to PostgreSQL.
pub fn describe_query(
    schema: &Schema,
    sql: &str,
    options: &QueryTypeOptions,
) -> Result<QueryDescription, QueryTypeError> {
    query::describe_postgres(schema, sql, options)
}
