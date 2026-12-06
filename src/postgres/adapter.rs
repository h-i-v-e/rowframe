use ::postgres::{Client, IsolationLevel};

use crate::{Dialect, Error, MigrationOptions, MigrationReport, Schema, model};
#[cfg(feature = "query-analysis")]
use crate::{QueryDescription, QueryTypeError, QueryTypeOptions, ResultColumn, query};

use super::objects::{Objects, apply as objects};
use super::{catalog, database_error, parser, planner, sql};

// Fixed across schema_conform releases so overlapping scopes serialize on the same database.
const MIGRATION_LOCK: i64 = i64::from_be_bytes(*b"schcfrm\0");

/// Infer a PostgreSQL statement's result column names and types in output order.
///
/// The supplied schema provides relation metadata. Computed result expressions
/// require explicit aliases. The analyzer works without a PostgreSQL connection.
#[cfg(feature = "query-analysis")]
pub fn infer_columns(schema: &Schema, sql: &str) -> Result<Vec<ResultColumn>, QueryTypeError> {
    infer_columns_with_options(schema, sql, &QueryTypeOptions::default())
}

/// Infer PostgreSQL result columns with a search path, parameter hints, or custom signatures.
#[cfg(feature = "query-analysis")]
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
#[cfg(feature = "query-analysis")]
pub fn describe_query(
    schema: &Schema,
    sql: &str,
    options: &QueryTypeOptions,
) -> Result<QueryDescription, QueryTypeError> {
    query::describe_postgres(schema, sql, options)
}

/// Reconcile declared PostgreSQL tables, routines, and triggers with `schema_sql`.
/// Pass an idle connection so the migration can own its transaction.
///
/// Use `allow_drops` to permit dropping omitted columns from declared tables and
/// omitted tables from schemas declared with `CREATE SCHEMA`. Obsolete supported
/// constraints and indexes on declared tables are reconciled in either mode.
/// PostgreSQL rolls back the transaction if a statement fails.
///
/// # Errors
///
/// Returns an error for invalid or unsupported schema declarations, unsupported
/// live definitions in scope, or failures reported by PostgreSQL.
pub fn migrate(
    client: &mut Client,
    schema_sql: &str,
    allow_drops: bool,
) -> Result<MigrationReport, Error> {
    let (desired, objects) = parser::parse_native(schema_sql)?;
    apply(client, &desired, &objects, allow_drops)
}

/// Parse and apply a schema written in any supported source dialect.
pub fn migrate_with_options(
    client: &mut Client,
    schema_sql: &str,
    source_dialect: Dialect,
    options: &MigrationOptions,
) -> Result<MigrationReport, Error> {
    migrate_schema(client, &Schema::parse(schema_sql, source_dialect)?, options)
}

/// Apply a previously parsed schema to PostgreSQL.
pub fn migrate_schema(
    client: &mut Client,
    schema: &Schema,
    options: &MigrationOptions,
) -> Result<MigrationReport, Error> {
    let (desired, objects) = prepared(schema)?;
    validate_names(&desired)?;
    apply(client, &desired, objects, options.allow_drops)
}

pub(crate) fn validate_schema(schema: &Schema) -> Result<(), Error> {
    let (desired, _) = prepared(schema)?;
    validate_names(&desired)?;
    planner::plan(&desired, &model::Schema::default(), false).map(drop)
}

fn prepared(schema: &Schema) -> Result<(model::Schema, &Objects), Error> {
    static EMPTY: Objects = Objects {
        routines: Vec::new(),
        triggers: Vec::new(),
    };
    if let Some(objects) = schema.native_postgres() {
        return Ok((schema.table_model()?, objects));
    }
    Ok((schema.postgres_model()?, &EMPTY))
}

fn validate_names(desired: &model::Schema) -> Result<(), Error> {
    for namespace in &desired.schemas {
        if !sql::valid_schema(namespace) {
            return Err(Error::InvalidSchema(format!(
                "invalid PostgreSQL namespace {namespace}"
            )));
        }
    }
    for (name, table) in &desired.tables {
        if !sql::valid_schema(&name.schema) || !sql::valid_identifier(&name.name) {
            return Err(Error::InvalidSchema(format!(
                "invalid PostgreSQL table name {}",
                name.quoted()
            )));
        }
        for identifier in table
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .chain(
                table
                    .constraints
                    .iter()
                    .filter_map(|key| key.name.as_deref()),
            )
            .chain(table.indexes.iter().map(|index| index.name.as_str()))
        {
            if !sql::valid_identifier(identifier) {
                return Err(Error::InvalidSchema(format!(
                    "invalid PostgreSQL identifier {identifier}"
                )));
            }
        }
    }
    parser::validate_relations(desired)
}

fn apply(
    client: &mut Client,
    desired: &model::Schema,
    objects: &Objects,
    allow_drops: bool,
) -> Result<MigrationReport, Error> {
    require_idle_connection(client)?;
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()
        .map_err(|source| database_error("begin migration", source))?;

    tx.batch_execute(
        "SET LOCAL search_path = pg_catalog, pg_temp; SET LOCAL standard_conforming_strings = on",
    )
    .map_err(|source| database_error("configure migration transaction", source))?;
    tx.query_one(
        "SELECT pg_catalog.pg_advisory_xact_lock($1)",
        &[&MIGRATION_LOCK],
    )
    .map_err(|source| database_error("acquire migration lock", source))?;

    let live = catalog::inspect(&mut tx, desired, allow_drops)?;
    let plan = planner::plan(desired, &live.schema, allow_drops)?;
    if !plan.statements.is_empty() || !objects.is_empty() {
        live.lock_tables(&mut tx)?;
        // PostgreSQL can re-resolve names after waiting for a table lock. Recheck
        // relation identities and definitions before applying statements by name.
        if catalog::inspect(&mut tx, desired, allow_drops)? != live {
            return Err(Error::ConcurrentSchemaChange);
        }
    }
    let mut native = objects::Reconciliation::new(objects);
    let mut applied_statements =
        native.detach_for_table_changes(&mut tx, desired, &live.schema, allow_drops)?;
    for statement in &plan.statements {
        tx.batch_execute(statement)
            .map_err(|source| database_error(statement.as_str(), source))?;
    }
    applied_statements += plan.statements.len() + native.apply(&mut tx)?;

    if !plan.statements.is_empty() {
        let applied = catalog::inspect(&mut tx, desired, allow_drops)?;
        let remaining = planner::plan(desired, &applied.schema, allow_drops)?;
        if let Some(statement) = remaining.statements.first() {
            return Err(Error::Unsupported(format!(
                "schema did not converge after applying the plan; next operation would be {statement}"
            )));
        }
    }

    tx.commit()
        .map_err(|source| database_error("commit migration", source))?;
    Ok(MigrationReport {
        applied_statements,
        skipped_drops: plan.skipped_drops,
    })
}

fn require_idle_connection(client: &mut Client) -> Result<(), Error> {
    let probe = |source| database_error("check migration connection", source);
    // A transaction-local setting reverts after a standalone query. If it survives
    // into the next command, restore it and keep the caller's transaction open.
    let row = client
        .query_one(
            "WITH prior AS MATERIALIZED (SELECT pg_catalog.current_setting('extra_float_digits') AS value)
             SELECT value, pg_catalog.set_config('extra_float_digits',
                    CASE WHEN value = '3' THEN '2' ELSE '3' END, true) FROM prior",
            &[],
        )
        .map_err(probe)?;
    let previous: &str = row.try_get(0).map_err(probe)?;
    let marker: &str = row.try_get(1).map_err(probe)?;
    let is_active: bool = client
        .query_one(
            "SELECT CASE WHEN pg_catalog.current_setting('extra_float_digits') = $1::text
                    THEN pg_catalog.set_config('extra_float_digits', $2::text, true) = $2::text
                    ELSE false END",
            &[&marker, &previous],
        )
        .map_err(probe)?
        .try_get(0)
        .map_err(probe)?;
    if is_active {
        return Err(Error::ActiveTransaction);
    }
    Ok(())
}
