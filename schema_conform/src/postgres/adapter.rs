use std::borrow::Cow;

use ::postgres::{Client, IsolationLevel, Transaction};

use crate::{Dialect, Error, MigrationOptions, MigrationReport, Schema, model};

use super::catalog::ImplicitDrops;
use super::migration_plan::{PostgresMigrationPhase, PostgresMigrationPlan};
use super::objects::{Objects, apply as objects};
use super::{catalog, database_error, parser, planner, sql, type_migration};

// Fixed across schema_conform releases so overlapping scopes serialize on the same database.
const MIGRATION_LOCK: i64 = i64::from_be_bytes(*b"schcfrm\0");
pub(super) const TRANSACTION_SETTINGS: &str =
    "SET LOCAL search_path = pg_catalog, pg_temp; SET LOCAL standard_conforming_strings = on";

pub(super) type PlanPolicy<'a> =
    dyn FnMut(PostgresMigrationPhase, &PostgresMigrationPlan) -> Result<(), Error> + 'a;

/// Reconcile declared PostgreSQL enums, tables, routines, and triggers with `schema_sql`.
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
    apply(client, &desired, &objects, allow_drops, None)
}

/// Parse and apply a schema written in any supported source dialect.
///
/// The source dialect selects the parser. To apply one declaration to several
/// targets, use [`Schema::parse`] once and call [`migrate_schema`] for each.
///
/// # Errors
///
/// Returns an error for an active transaction, unsupported definitions, lock conflicts, or database errors.
pub fn migrate_with_options(
    client: &mut Client,
    schema_sql: &str,
    source_dialect: Dialect,
    options: &MigrationOptions,
) -> Result<MigrationReport, Error> {
    migrate_schema(client, &Schema::parse(schema_sql, source_dialect)?, options)
}

/// Apply a previously parsed schema to PostgreSQL.
///
/// Use the options supplied to [`Schema::validate_for`]. The adapter checks the
/// live catalog and applies the required operations on the supplied connection.
///
/// # Errors
///
/// Returns an error for an active transaction, unsupported definitions, lock conflicts, or database errors.
pub fn migrate_schema(
    client: &mut Client,
    schema: &Schema,
    options: &MigrationOptions,
) -> Result<MigrationReport, Error> {
    let (desired, objects) = prepared(schema)?;
    validate_names(&desired)?;
    apply(client, &desired, objects, options.allow_drops, None)
}

/// Apply a parsed schema after checking the plan under migration locks.
///
/// The callback runs once, including for a no-op plan, before any declarative
/// DDL. An error rolls back the transaction. The plan includes known implicit
/// drops and lists native declarations whose reconciliation may require trial
/// DDL. A policy that requires a complete plan can reject those declarations
/// with [`Error::MigrationPlanRejected`].
///
/// Coordinate out-of-band changes, particularly schema renames and changes to
/// routines and types, with the migration advisory lock.
///
/// # Example
///
/// Reject plans that can remove objects, including implicit dependencies.
/// The check also rejects deferred routines or triggers whose changes are
/// unknown at planning time.
///
/// ```no_run
/// use schema_conform::{Error, MigrationOptions, Schema};
/// use schema_conform::postgres::{migrate_schema_with_policy, PostgresMigrationOperationKind};
///
/// # fn apply(client: &mut postgres::Client, schema: &Schema) -> Result<(), Error> {
/// let report = migrate_schema_with_policy(client, schema, &MigrationOptions::default(), |plan| {
///     let removes_objects = plan.operations.iter().any(|op| {
///         op.kind == PostgresMigrationOperationKind::DropsObject || !op.implicit_drops.is_empty()
///     });
///     if removes_objects || !plan.is_complete() {
///         return Err(Error::MigrationPlanRejected("manual review required".into()));
///     }
///     Ok(())
/// })?;
/// println!("Applied {} statements", report.applied_statements);
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Propagates the policy's error or a schema, planning, or database failure.
pub fn migrate_schema_with_policy(
    client: &mut Client,
    schema: &Schema,
    options: &MigrationOptions,
    mut policy: impl FnMut(&PostgresMigrationPlan) -> Result<(), Error>,
) -> Result<MigrationReport, Error> {
    let (desired, objects) = prepared(schema)?;
    validate_names(&desired)?;
    apply(
        client,
        &desired,
        objects,
        options.allow_drops,
        Some(&mut |_, plan| policy(plan)),
    )
}

/// Preview a PostgreSQL migration in a read-only transaction on an idle connection.
///
/// Table operations use the same diff as [`migrate`]. Routines and triggers are
/// listed as deferred native objects because their reconciliation can require
/// executing trial DDL during apply. `allow_drops` governs omitted tables and
/// columns. Obsolete supported constraints and indexes can be removed in either mode.
pub fn plan(
    client: &mut Client,
    schema_sql: &str,
    allow_drops: bool,
) -> Result<PostgresMigrationPlan, Error> {
    let (desired, objects) = parser::parse_native(schema_sql)?;
    preview(client, &desired, &objects, allow_drops)
}

/// Preview a migration from a previously parsed schema on an idle PostgreSQL connection.
/// See [`plan`] for the scope and behavior of the preview.
///
/// A preview can become stale before apply. For a decision that must hold
/// when the DDL runs, use [`migrate_schema_with_policy`]. Inspect both
/// [`PostgresMigrationPlan::operations`] and [`PostgresMigrationPlan::deferred_native_objects`].
///
/// # Example
///
/// ```no_run
/// use schema_conform::{Dialect, MigrationOptions, Schema, postgres::plan_schema};
///
/// # fn preview(client: &mut postgres::Client) -> Result<(), schema_conform::Error> {
/// let schema = Schema::parse("CREATE TABLE account (id bigint PRIMARY KEY)", Dialect::Postgres)?;
/// let plan = plan_schema(client, &schema, &MigrationOptions::default())?;
/// for operation in &plan.operations {
///     println!("{:?} {}", operation.kind, operation.sql);
/// }
/// if !plan.is_complete() {
///     println!("Review native objects before applying");
/// }
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// An active transaction, an analysis-only schema, unsupported definitions,
/// or a failed catalog read prevents the preview.
pub fn plan_schema(
    client: &mut Client,
    schema: &Schema,
    options: &MigrationOptions,
) -> Result<PostgresMigrationPlan, Error> {
    let (desired, objects) = prepared(schema)?;
    validate_names(&desired)?;
    preview(client, &desired, objects, options.allow_drops)
}

pub(crate) fn validate_schema(schema: &Schema) -> Result<(), Error> {
    let (desired, _) = prepared(schema)?;
    validate_names(&desired)?;
    planner::plan(
        &desired,
        &model::Schema::default(),
        type_migration::TypePlan::default(),
        false,
        &ImplicitDrops::default(),
    )
    .map(drop)
}

pub(super) fn prepared(schema: &Schema) -> Result<(Cow<'_, model::Schema>, &Objects), Error> {
    static EMPTY: Objects = Objects {
        routines: Vec::new(),
        triggers: Vec::new(),
        #[cfg(feature = "query-analysis")]
        composites: Vec::new(),
    };
    if let Some((model, objects)) = schema.native_postgres() {
        return Ok((Cow::Borrowed(model), objects));
    }
    Ok((Cow::Owned(schema.postgres_model()?), &EMPTY))
}

pub(super) fn validate_names(desired: &model::Schema) -> Result<(), Error> {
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

fn preview(
    client: &mut Client,
    desired: &model::Schema,
    objects: &Objects,
    allow_drops: bool,
) -> Result<PostgresMigrationPlan, Error> {
    require_idle_connection(client, "check migration plan connection")?;
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .map_err(|source| database_error("begin migration plan", source))?;
    tx.batch_execute(TRANSACTION_SETTINGS)
        .map_err(|source| database_error("configure migration plan transaction", source))?;

    let live = catalog::inspect(&mut tx, desired, allow_drops)?;
    let implicit_drops = live.inspect_implicit_drops(&mut tx)?;
    let mut plan = plan_operations(&mut tx, desired, &live, allow_drops, &implicit_drops)?;
    plan.deferred_native_objects = objects.deferred_migration_objects();

    tx.commit()
        .map_err(|source| database_error("finish migration plan", source))?;
    Ok(plan)
}

fn plan_operations(
    tx: &mut Transaction<'_>,
    desired: &model::Schema,
    live: &catalog::LiveSchema,
    allow_drops: bool,
    implicit_drops: &ImplicitDrops,
) -> Result<PostgresMigrationPlan, Error> {
    let types = type_migration::plan(desired, &live.postgres_types)?;
    let desired = type_migration::normalize_external_types(tx, desired)?;
    planner::plan(&desired, &live.schema, types, allow_drops, implicit_drops)
}

fn apply(
    client: &mut Client,
    desired: &model::Schema,
    objects: &Objects,
    allow_drops: bool,
    policy: Option<&mut PlanPolicy<'_>>,
) -> Result<MigrationReport, Error> {
    let mut tx = begin_migration(client)?;
    let report = reconcile(
        &mut tx,
        desired,
        objects,
        allow_drops,
        PostgresMigrationPhase::Reconciliation,
        policy,
    )?;
    tx.commit()
        .map_err(|source| database_error("commit migration", source))?;
    Ok(report)
}

pub(super) fn begin_migration(client: &mut Client) -> Result<Transaction<'_>, Error> {
    require_idle_connection(client, "check migration connection")?;
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::ReadCommitted)
        .start()
        .map_err(|source| database_error("begin migration", source))?;

    tx.batch_execute(TRANSACTION_SETTINGS)
        .map_err(|source| database_error("configure migration transaction", source))?;
    tx.query_one(
        "SELECT pg_catalog.pg_advisory_xact_lock($1)",
        &[&MIGRATION_LOCK],
    )
    .map_err(|source| database_error("acquire migration lock", source))?;
    Ok(tx)
}

pub(super) fn reconcile(
    tx: &mut Transaction<'_>,
    desired: &model::Schema,
    objects: &Objects,
    allow_drops: bool,
    phase: PostgresMigrationPhase,
    policy: Option<&mut PlanPolicy<'_>>,
) -> Result<MigrationReport, Error> {
    let live = catalog::inspect(tx, desired, allow_drops)?;
    let implicit_drops = if policy.is_some() {
        lock_catalog(tx, desired, allow_drops, &live)?;
        live.inspect_implicit_drops(tx)?
    } else {
        ImplicitDrops::default()
    };
    let mut plan = plan_operations(tx, desired, &live, allow_drops, &implicit_drops)?;
    if phase == PostgresMigrationPhase::Expansion {
        check_expansion(&plan, objects)?;
    }
    if let Some(policy) = policy {
        plan.deferred_native_objects = objects.deferred_migration_objects();
        policy(phase, &plan)?;
    } else if !plan.operations.is_empty() || !objects.is_empty() {
        lock_catalog(tx, desired, allow_drops, &live)?;
    }
    let mut native = objects::Reconciliation::new(objects);
    let mut applied_statements =
        native.detach_for_table_changes(tx, desired, &live.schema, allow_drops)?;
    for operation in &plan.operations {
        tx.batch_execute(&operation.sql)
            .map_err(|source| database_error(&operation.sql, source))?;
    }
    applied_statements += plan.operations.len() + native.apply(tx)?;

    if !plan.operations.is_empty() {
        check_convergence(tx, desired, allow_drops)?;
    }

    Ok(MigrationReport {
        applied_statements,
        skipped_drops: plan.skipped_drops,
    })
}

fn lock_catalog(
    tx: &mut Transaction<'_>,
    desired: &model::Schema,
    allow_drops: bool,
    live: &catalog::LiveSchema,
) -> Result<(), Error> {
    live.lock_tables(tx)?;
    // PostgreSQL can resolve names again after waiting for a table lock.
    // Recheck relation identities and definitions before applying SQL by name.
    if catalog::inspect(tx, desired, allow_drops)? != *live {
        return Err(Error::ConcurrentSchemaChange);
    }
    Ok(())
}

pub(super) fn check_convergence(
    tx: &mut Transaction<'_>,
    desired: &model::Schema,
    allow_drops: bool,
) -> Result<(), Error> {
    let applied = catalog::inspect(tx, desired, allow_drops)?;
    let remaining = plan_operations(
        tx,
        desired,
        &applied,
        allow_drops,
        &ImplicitDrops::default(),
    )?;
    if let Some(operation) = remaining.operations.first() {
        return Err(Error::Unsupported(format!(
            "schema did not converge after applying the plan; next operation would be {}",
            operation.sql
        )));
    }
    Ok(())
}

#[cfg(feature = "postgres-exceptions")]
pub(super) fn check_after_exceptions(
    tx: &mut Transaction<'_>,
    desired: &model::Schema,
    objects: &Objects,
    allow_drops: bool,
) -> Result<(), Error> {
    check_convergence(tx, desired, allow_drops)?;
    if !objects.is_empty() && objects::Reconciliation::new(objects).apply(tx)? != 0 {
        return Err(Error::Unsupported(
            "an after-reconcile exception changed a declared routine or trigger".into(),
        ));
    }
    Ok(())
}

fn check_expansion(plan: &PostgresMigrationPlan, objects: &Objects) -> Result<(), Error> {
    use super::migration_plan::{
        PostgresMigrationAction, PostgresMigrationOperationKind, PostgresMigrationTarget,
    };

    if !objects.is_empty() {
        return Err(Error::Unsupported(
            "an exception expansion schema cannot add routines or triggers".into(),
        ));
    }
    for operation in &plan.operations {
        let alters_existing_column = operation.action == PostgresMigrationAction::Alter
            && matches!(operation.target, PostgresMigrationTarget::Column { .. });
        if operation.kind == PostgresMigrationOperationKind::DropsObject || alters_existing_column {
            return Err(Error::Unsupported(format!(
                "an exception expansion schema must be additive: {}",
                operation.sql
            )));
        }
    }
    Ok(())
}

pub(super) fn require_idle_connection(client: &mut Client, operation: &str) -> Result<(), Error> {
    let probe = |source| database_error(operation, source);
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
