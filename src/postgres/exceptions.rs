use std::collections::BTreeMap;

use ::postgres::{Client, Transaction};

use crate::{Error, MigrationOptions, MigrationReport, Schema, model};

use super::migration_plan::{PostgresMigrationPhase, PostgresMigrationPlan};
use super::{adapter, catalog, database_error};

mod script;
mod storage;

pub use script::{ExceptionAction, ExceptionPhase, ExceptionScope, MigrationException};
pub use storage::{ExceptionDisposition, ExceptionRecord, exception_history};

/// How to handle a deployment's pending exceptions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ExceptionMode {
    /// Execute all pending exceptions.
    #[default]
    Upgrade,
    /// Build the schema directly. Record upgrade-only exceptions as baselined
    /// after checking that no managed relation or enum already exists.
    FreshInstall,
    /// Adopt an existing installation. Checks must pass before any pending
    /// exception at or below this version can be recorded as baselined.
    BaselineThrough(i64),
}

/// The application ledger and optional intermediate schema for an upgrade.
#[derive(Clone, Copy, Debug)]
pub struct ExceptionOptions<'a> {
    /// A stable application-specific ledger name within the database.
    pub ledger: &'a str,
    /// Whether to run or baseline eligible pending exceptions.
    pub mode: ExceptionMode,
    /// The additive intermediate schema required by pending `AfterExpand` work.
    /// The final desired schema is reconciled after that work has completed.
    pub expand: Option<&'a Schema>,
}

impl<'a> ExceptionOptions<'a> {
    /// Start with upgrade mode and no intermediate expansion schema.
    pub const fn new(ledger: &'a str) -> Self {
        Self {
            ledger,
            mode: ExceptionMode::Upgrade,
            expand: None,
        }
    }
}

/// Committed declarative changes and exception ledger decisions.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct ExceptionMigrationReport {
    /// Final migration report, with intermediate DDL included in the count.
    pub migration: MigrationReport,
    /// Versions executed or verified during this run, in execution order.
    pub applied: Vec<i64>,
    /// Versions newly recorded as baselined.
    pub baselined: Vec<i64>,
    /// Supplied versions already present with the same checksum.
    pub already_recorded: Vec<i64>,
}

/// Reconcile a PostgreSQL schema with optional, versioned exceptions.
///
/// The reconciliation, transactional exceptions, and ledger records commit
/// together under the same advisory lock as a normal migration. Exceptions
/// run in phase order, then in version order within each phase. Pass the
/// current manifest in ascending version order. An archived prefix may be
/// omitted. A manifest behind the ledger or with a missing active version is
/// rejected, as is any changed recorded exception or newly supplied exception
/// below the ledger's highest version.
///
/// An empty manifest reconciles the schema without creating a ledger, provided
/// the selected ledger has no recorded history.
pub fn migrate_with_exceptions(
    client: &mut Client,
    schema: &Schema,
    migration_options: &MigrationOptions,
    options: &ExceptionOptions<'_>,
    manifest: &[MigrationException<'_>],
) -> Result<ExceptionMigrationReport, Error> {
    migrate(client, schema, migration_options, options, manifest, None)
}

/// Reconcile a PostgreSQL schema with versioned exceptions and a plan policy.
///
/// The policy runs under migration locks before applying the plan for each
/// schema, including the optional expansion. It receives the phase and the
/// same plan that the migration will use. Returning an error rolls back the
/// exception ledger and transactional changes, including earlier phases.
///
/// The policy covers declarative reconciliation. Exception scripts follow
/// their own validation and execute in phase order, so a pending script may
/// have run by the time the policy sees a plan. Native object reconciliation
/// may use trial DDL, as described by [`PostgresMigrationPlan`].
pub fn migrate_with_exceptions_and_policy(
    client: &mut Client,
    schema: &Schema,
    migration_options: &MigrationOptions,
    options: &ExceptionOptions<'_>,
    manifest: &[MigrationException<'_>],
    mut policy: impl FnMut(PostgresMigrationPhase, &PostgresMigrationPlan) -> Result<(), Error>,
) -> Result<ExceptionMigrationReport, Error> {
    migrate(
        client,
        schema,
        migration_options,
        options,
        manifest,
        Some(&mut policy),
    )
}

fn migrate(
    client: &mut Client,
    schema: &Schema,
    migration_options: &MigrationOptions,
    options: &ExceptionOptions<'_>,
    manifest: &[MigrationException<'_>],
    mut policy: Option<&mut adapter::PlanPolicy<'_>>,
) -> Result<ExceptionMigrationReport, Error> {
    storage::validate_ledger(options.ledger)?;
    script::validate(manifest)?;
    if matches!(options.mode, ExceptionMode::BaselineThrough(version) if version <= 0) {
        return Err(Error::InvalidExceptionLedger(
            "baseline version must be positive".into(),
        ));
    }

    let (desired, objects) = adapter::prepared(schema)?;
    adapter::validate_names(&desired)?;
    let mut tx = adapter::begin_migration(client)?;
    let history = if manifest.is_empty() {
        storage::load_existing(&mut tx, options.ledger)?
    } else {
        script::configure(&mut tx)?;
        storage::initialize(&mut tx)?;
        storage::load(&mut tx, options.ledger)?
    };
    let mut report = ExceptionMigrationReport::default();
    let pending = pending_exceptions(manifest, &history, &mut report.already_recorded)?;
    let starting_fresh =
        options.mode == ExceptionMode::FreshInstall && (!pending.is_empty() || history.is_empty());
    if starting_fresh {
        if !history.is_empty() {
            return Err(Error::InvalidExceptionLedger(
                "fresh install has recorded history; use upgrade mode for new exceptions".into(),
            ));
        }
        check_fresh_schema(&mut tx, &desired)?;
    }
    let mut run = ExceptionRun {
        ledger: options.ledger,
        expected_history: history,
        report,
    };
    let pending = run.baseline(&mut tx, pending, options.mode)?;
    let expansion = if pending
        .iter()
        .any(|item| item.script.phase == ExceptionPhase::AfterExpand)
    {
        let schema = options.expand.ok_or_else(|| {
            Error::InvalidExceptionLedger(
                "pending AfterExpand work needs an expansion schema".into(),
            )
        })?;
        let (expansion, objects) = adapter::prepared(schema)?;
        adapter::validate_names(&expansion)?;
        if starting_fresh {
            check_fresh_schema(&mut tx, &expansion)?;
        }
        Some((expansion, objects))
    } else {
        None
    };
    run.phase(&mut tx, &pending, ExceptionPhase::BeforeReconcile)?;
    let mut expansion_count = 0;
    if let Some((expansion, expansion_objects)) = expansion {
        expansion_count = adapter::reconcile(
            &mut tx,
            &expansion,
            expansion_objects,
            false,
            PostgresMigrationPhase::Expansion,
            policy.as_deref_mut(),
        )?
        .applied_statements;
    }
    run.phase(&mut tx, &pending, ExceptionPhase::AfterExpand)?;
    let allow_drops = migration_options.allow_drops;
    run.report.migration = adapter::reconcile(
        &mut tx,
        &desired,
        objects,
        allow_drops,
        PostgresMigrationPhase::Reconciliation,
        policy,
    )?;
    run.report.migration.applied_statements += expansion_count;
    if run.phase(&mut tx, &pending, ExceptionPhase::AfterReconcile)? {
        adapter::check_after_exceptions(&mut tx, &desired, objects, allow_drops)?;
    }
    if !manifest.is_empty() && storage::load_existing(&mut tx, run.ledger)? != run.expected_history
    {
        return Err(Error::InvalidExceptionLedger(
            "recorded history changed during migration".into(),
        ));
    }
    tx.commit()
        .map_err(|source| database_error("commit migration with exceptions", source))?;
    Ok(run.report)
}

struct Pending<'a, 'sql> {
    script: &'a MigrationException<'sql>,
    checksum: [u8; 32],
}

fn pending_exceptions<'a, 'sql>(
    manifest: &'a [MigrationException<'sql>],
    history: &BTreeMap<i64, ExceptionRecord>,
    already_recorded: &mut Vec<i64>,
) -> Result<Vec<Pending<'a, 'sql>>, Error> {
    let highest = history.last_key_value().map_or(0, |(&version, _)| version);
    let latest = manifest.last().map_or(0, |script| script.version);
    if latest < highest {
        return Err(Error::InvalidExceptionLedger(format!(
            "manifest ends at version {latest}, behind recorded version {highest}",
        )));
    }
    if let Some(first) = manifest.first()
        && let Some((&version, _)) = history.range(first.version..).find(|&(&version, _)| {
            manifest
                .binary_search_by_key(&version, |script| script.version)
                .is_err()
        })
    {
        return Err(Error::InvalidExceptionLedger(format!(
            "active manifest omits recorded version {version}",
        )));
    }

    let mut pending = Vec::new();
    for script in manifest {
        let version = script.version;
        let checksum = script::checksum(script);
        if let Some(record) = history.get(&version) {
            if checksum != record.checksum {
                return Err(Error::InvalidMigrationException {
                    version,
                    reason: "checksum differs from the ledger".into(),
                });
            }
            already_recorded.push(version);
        } else {
            if version < highest {
                return Err(Error::InvalidMigrationException {
                    version,
                    reason: format!("unrecorded version is below recorded version {highest}"),
                });
            }
            pending.push(Pending { script, checksum });
        }
    }
    Ok(pending)
}

fn check_fresh_schema(tx: &mut Transaction<'_>, desired: &model::Schema) -> Result<(), Error> {
    // Include omitted relations in fully managed namespaces even when their
    // removal is disabled. They are evidence of an existing installation.
    let live = catalog::inspect(tx, desired, true)?;
    if let Some(name) = live.schema.tables.keys().next() {
        return Err(Error::InvalidExceptionLedger(format!(
            "fresh install found existing managed relation {}",
            name.quoted(),
        )));
    }
    if let Some(name) = live
        .postgres_types
        .first_existing_enum(&desired.postgres_types)
    {
        return Err(Error::InvalidExceptionLedger(format!(
            "fresh install found existing managed enum {name}"
        )));
    }
    Ok(())
}

struct ExceptionRun<'a> {
    ledger: &'a str,
    expected_history: BTreeMap<i64, ExceptionRecord>,
    report: ExceptionMigrationReport,
}

impl ExceptionRun<'_> {
    fn baseline<'a, 'sql>(
        &mut self,
        tx: &mut Transaction<'_>,
        pending: Vec<Pending<'a, 'sql>>,
        mode: ExceptionMode,
    ) -> Result<Vec<Pending<'a, 'sql>>, Error> {
        if mode == ExceptionMode::Upgrade {
            return Ok(pending);
        }
        // Tightly couple removal from the pending queue with writing its
        // marker. A later failure rolls all markers back with the migration.
        let mut remaining = Vec::new();
        for item in pending {
            let script = item.script;
            match mode {
                ExceptionMode::FreshInstall if script.scope == ExceptionScope::UpgradeOnly => {}
                ExceptionMode::BaselineThrough(through) if script.version <= through => {
                    script::verify(tx, script)?;
                }
                _ => {
                    remaining.push(item);
                    continue;
                }
            }
            self.record(tx, &item, ExceptionDisposition::Baselined)?;
            self.report.baselined.push(script.version);
        }
        Ok(remaining)
    }

    fn phase(
        &mut self,
        tx: &mut Transaction<'_>,
        pending: &[Pending<'_, '_>],
        phase: ExceptionPhase,
    ) -> Result<bool, Error> {
        let mut ran_sql = false;
        for item in pending.iter().filter(|item| item.script.phase == phase) {
            let script = item.script;
            script::run(tx, script)?;
            self.record(tx, item, ExceptionDisposition::Applied)?;
            self.report.applied.push(script.version);
            ran_sql |= matches!(script.action, ExceptionAction::Sql(_));
        }
        Ok(ran_sql)
    }

    fn record(
        &mut self,
        tx: &mut Transaction<'_>,
        pending: &Pending<'_, '_>,
        disposition: ExceptionDisposition,
    ) -> Result<(), Error> {
        let version = pending.script.version;
        let record = storage::insert(tx, self.ledger, version, &pending.checksum, disposition)?;
        self.expected_history.insert(version, record);
        Ok(())
    }
}
