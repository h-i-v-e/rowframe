use crate::{QueryDescription, QueryTypeError, QueryTypeOptions, ResultColumn, Schema, query};

/// Infer a PostgreSQL statement's result column names and types in output order.
///
/// The supplied schema provides relation metadata. Computed result expressions
/// require explicit aliases. The analyzer works without a PostgreSQL connection.
///
/// Use [`describe_query`] when parameter metadata, nullability or a row
/// bound is needed. Use [`infer_columns_with_options`] to supply hints.
///
/// # Errors
///
/// Returns [`QueryTypeError`] for an unsupported statement, unresolvable
/// reference or projection whose name or type cannot be inferred.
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
///
/// Use [`crate::RowBound::AtMostOne`] to distinguish an optional row from
/// an unbounded result. An optional row and a nullable field are independent.
/// A command without `RETURNING` has `returns_rows == false`.
///
/// ```
/// use schema_conform::{QueryTypeOptions, RowBound, Schema, postgres::describe_query};
/// use schema_conform::schema::{ColumnType, IntegerWidth};
///
/// let schema = Schema::parse_postgres_for_queries(
///     "CREATE TABLE account (id bigint PRIMARY KEY, email text)", &[], &[],
/// )?;
/// let description = describe_query(
///     &schema, "SELECT email FROM account WHERE id = $1", &QueryTypeOptions::default(),
/// )?;
/// assert_eq!(description.row_bound, RowBound::AtMostOne);
/// assert_eq!(description.parameter_types["$1"], ColumnType::Integer(IntegerWidth::Big));
/// assert!(description.columns[0].nullable);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// # Errors
///
/// Returns [`QueryTypeError`] when the SQL is invalid, a name or type cannot
/// be resolved, or the statement uses a construct outside the analyzer's scope.
pub fn describe_query(
    schema: &Schema,
    sql: &str,
    options: &QueryTypeOptions,
) -> Result<QueryDescription, QueryTypeError> {
    query::describe_postgres(schema, sql, options)
}
