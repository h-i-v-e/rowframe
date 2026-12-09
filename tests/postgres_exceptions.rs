#![cfg(feature = "postgres-exceptions")]

use std::sync::Barrier;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use postgres::{Client, NoTls};
use schema_conform::postgres::{
    ExceptionAction, ExceptionDisposition, ExceptionMigrationReport, ExceptionMode,
    ExceptionOptions, ExceptionPhase, ExceptionScope, MigrationException, PostgresMigrationAction,
    PostgresMigrationPhase, exception_history, migrate_schema, migrate_with_exceptions,
    migrate_with_exceptions_and_policy, plan_schema,
};
use schema_conform::{Dialect, Error, MigrationOptions, Schema};

const TEST_DATABASE_URL: &str = "SCHEMA_CONFORM_TEST_DATABASE_URL";
static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

struct TestDatabase {
    client: Client,
    namespace: String,
}

impl TestDatabase {
    fn connect() -> Client {
        let url = std::env::var(TEST_DATABASE_URL)
            .expect("set SCHEMA_CONFORM_TEST_DATABASE_URL to a disposable PostgreSQL database");
        Client::connect(&url, NoTls).expect("connect to the PostgreSQL test database")
    }

    fn run(test: impl FnOnce(&mut Client, &str, &str)) {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let namespace = format!("sc_exc_{:x}_{timestamp:x}_{id:x}", std::process::id());
        let mut database = Self {
            client: Self::connect(),
            namespace,
        };
        let ledger = format!("{}-ledger", database.namespace);
        test(&mut database.client, &database.namespace, &ledger);
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        if let Err(error) = self
            .client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.namespace))
        {
            eprintln!("could not clean up PostgreSQL exception test schemas: {error}");
        }
    }
}

fn records_schema(namespace: &str, columns: &str) -> Schema {
    Schema::parse(
        &format!(
            "CREATE SCHEMA {namespace};
             CREATE TABLE {namespace}.records (
                 id integer CONSTRAINT records_pk PRIMARY KEY{columns}
             )"
        ),
        Dialect::Postgres,
    )
    .unwrap()
}

fn migrate(
    client: &mut Client,
    desired: &Schema,
    ledger: &str,
    mode: ExceptionMode,
    expand: Option<&Schema>,
    exceptions: &[MigrationException<'_>],
) -> Result<ExceptionMigrationReport, Error> {
    migrate_with_exceptions(
        client,
        desired,
        &MigrationOptions::default(),
        &ExceptionOptions {
            ledger,
            mode,
            expand,
        },
        exceptions,
    )
}

fn has_relation(client: &mut Client, relation: &str) -> bool {
    client
        .query_one("SELECT to_regclass($1) IS NOT NULL", &[&relation])
        .unwrap()
        .get(0)
}

fn verify_after_reconcile(version: i64, check: &str) -> MigrationException<'_> {
    MigrationException {
        version,
        phase: ExceptionPhase::AfterReconcile,
        scope: ExceptionScope::UpgradeOnly,
        action: ExceptionAction::VerifyOnly,
        check,
    }
}

fn assert_reconciled(client: &mut Client, desired: &Schema) {
    let plan = plan_schema(client, desired, &MigrationOptions::default()).unwrap();
    assert!(plan.operations.is_empty(), "{plan:?}");
    assert!(plan.skipped_drops.is_empty(), "{plan:?}");
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn fresh_install_distinguishes_managed_enums_from_external_type_dependencies() {
    TestDatabase::run(|client, namespace, ledger| {
        let status = format!("{namespace}.status");
        let quantity = format!("{namespace}.quantity");
        let records = format!("{namespace}.records");
        let desired = Schema::parse_postgres_with_external_types(
            &format!(
                "CREATE SCHEMA {namespace};
                 CREATE TYPE {status} AS ENUM ('active');
                 CREATE TABLE {records} (status {status}, quantity {quantity})"
            ),
            &[&quantity],
        )
        .unwrap();
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {namespace}; CREATE TYPE {status} AS ENUM ('active')"
            ))
            .unwrap();

        let create_dependency = format!("CREATE DOMAIN {quantity} AS integer CHECK (VALUE >= 0)");
        let verify_dependency = format!("SELECT pg_catalog.to_regtype('{quantity}') IS NOT NULL");
        let manifest = [MigrationException {
            version: 1,
            phase: ExceptionPhase::BeforeReconcile,
            scope: ExceptionScope::AllInstalls,
            action: ExceptionAction::Sql(&create_dependency),
            check: &verify_dependency,
        }];
        let error = migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::FreshInstall,
            None,
            &manifest,
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::InvalidExceptionLedger(message) if message.contains(&status))
        );
        assert!(!has_relation(client, &records));
        assert!(exception_history(client, ledger).unwrap().is_empty());

        client
            .batch_execute(&format!("DROP TYPE {status}"))
            .unwrap();
        let report = migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::FreshInstall,
            None,
            &manifest,
        )
        .unwrap();
        assert_eq!(report.applied, [1]);
        assert_reconciled(client, &desired);
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn fresh_and_upgrade_reach_the_same_schema_and_preserve_legacy_rows() {
    for mode in [ExceptionMode::FreshInstall, ExceptionMode::Upgrade] {
        TestDatabase::run(|client, namespace, ledger| {
            let desired = records_schema(namespace, ", note text NOT NULL, key text NOT NULL");
            let expand = records_schema(namespace, ", note text NOT NULL, key text");
            client
                .batch_execute("SET default_transaction_read_only = on")
                .unwrap();
            let initial_history = exception_history(client, ledger);
            client
                .batch_execute("SET default_transaction_read_only = off")
                .unwrap();
            assert!(initial_history.unwrap().is_empty());
            if matches!(mode, ExceptionMode::Upgrade) {
                client
                    .batch_execute(&format!(
                        "CREATE SCHEMA {namespace};
                         CREATE TABLE {namespace}.records (
                             id integer CONSTRAINT records_pk PRIMARY KEY,
                             old_note text NOT NULL
                         );
                         INSERT INTO {namespace}.records VALUES (1, 'Kept');"
                    ))
                    .unwrap();
            }

            let rename = format!("ALTER TABLE {namespace}.records RENAME COLUMN old_note TO note");
            let renamed = format!(
                "SELECT EXISTS (
                     SELECT 1 FROM pg_attribute
                     WHERE attrelid = '{namespace}.records'::regclass
                       AND attname = 'note' AND NOT attisdropped
                 )"
            );
            let backfill =
                format!("UPDATE {namespace}.records SET key = lower(note) WHERE key IS NULL");
            let backfilled =
                format!("SELECT NOT EXISTS (SELECT 1 FROM {namespace}.records WHERE key IS NULL)");
            let seed = format!("INSERT INTO {namespace}.records VALUES (2, 'Seed', 'seed')");
            let seeded = format!(
                "SELECT EXISTS (
                     SELECT 1 FROM {namespace}.records
                     WHERE id = 2 AND note = 'Seed' AND key = 'seed'
                 )"
            );
            let exceptions = [
                MigrationException {
                    version: 10,
                    phase: ExceptionPhase::BeforeReconcile,
                    scope: ExceptionScope::UpgradeOnly,
                    action: ExceptionAction::Sql(&rename),
                    check: &renamed,
                },
                MigrationException {
                    version: 20,
                    phase: ExceptionPhase::AfterExpand,
                    scope: ExceptionScope::UpgradeOnly,
                    action: ExceptionAction::Sql(&backfill),
                    check: &backfilled,
                },
                MigrationException {
                    version: 30,
                    phase: ExceptionPhase::AfterReconcile,
                    scope: ExceptionScope::AllInstalls,
                    action: ExceptionAction::Sql(&seed),
                    check: &seeded,
                },
            ];
            let report =
                migrate(client, &desired, ledger, mode, Some(&expand), &exceptions).unwrap();
            assert!(report.already_recorded.is_empty());
            let rows = client
                .query(
                    &format!("SELECT id, note, key FROM {namespace}.records ORDER BY id"),
                    &[],
                )
                .unwrap();
            let expected: &[(i32, &str, &str)] = if matches!(mode, ExceptionMode::FreshInstall) {
                assert_eq!(report.applied, [30]);
                assert_eq!(report.baselined, [10, 20]);
                &[(2, "Seed", "seed")]
            } else {
                assert_eq!(report.applied, [10, 20, 30]);
                assert!(report.baselined.is_empty());
                &[(1, "Kept", "kept"), (2, "Seed", "seed")]
            };
            let values: Vec<_> = rows
                .iter()
                .map(|row| {
                    (
                        row.get::<_, i32>(0),
                        row.get::<_, &str>(1),
                        row.get::<_, &str>(2),
                    )
                })
                .collect();
            assert_eq!(values, expected);
            assert_reconciled(client, &desired);

            let repeat = migrate(
                client,
                &desired,
                ledger,
                ExceptionMode::Upgrade,
                Some(&expand),
                &exceptions,
            )
            .unwrap();
            assert_eq!(repeat.already_recorded, [10, 20, 30]);
            assert!(repeat.applied.is_empty());
            assert_eq!(repeat.migration.applied_statements, 0);
            let historical_disposition = if matches!(mode, ExceptionMode::FreshInstall) {
                ExceptionDisposition::Baselined
            } else {
                ExceptionDisposition::Applied
            };
            let history = exception_history(client, ledger).unwrap();
            assert!(
                history
                    .iter()
                    .map(|record| (record.version, record.disposition))
                    .eq([
                        (10, historical_disposition),
                        (20, historical_disposition),
                        (30, ExceptionDisposition::Applied),
                    ])
            );
        });
    }
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn rejects_stale_modified_and_out_of_order_history_without_changing_it() {
    TestDatabase::run(|client, namespace, ledger| {
        let desired = records_schema(namespace, "");
        let committed = verify_after_reconcile(20, "SELECT true");
        migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::Upgrade,
            None,
            &[committed],
        )
        .unwrap();
        let history = exception_history(client, ledger).unwrap();
        assert_eq!(history.len(), 1);

        let modified = verify_after_reconcile(20, "SELECT TRUE");
        let inserted = verify_after_reconcile(10, "SELECT true");
        let next = verify_after_reconcile(30, "SELECT true");
        for (manifest, failure_version) in [
            (&[][..], None),
            (&[inserted][..], None),
            (&[modified][..], Some(20)),
            (&[inserted, committed][..], Some(10)),
            (&[inserted, next][..], None),
        ] {
            let error = migrate(
                client,
                &desired,
                ledger,
                ExceptionMode::Upgrade,
                None,
                manifest,
            )
            .expect_err("a manifest contradicting recorded history should be rejected");
            match (failure_version, &error) {
                (None, Error::InvalidExceptionLedger(_)) => {}
                (Some(expected), Error::InvalidMigrationException { version, .. }) => {
                    assert_eq!(*version, expected);
                }
                _ => panic!("unexpected rejection for {manifest:?}: {error}"),
            }
            assert_eq!(exception_history(client, ledger).unwrap(), history);
        }

        let obsolete = format!("{namespace}.obsolete");
        client
            .batch_execute(&format!("CREATE TABLE {obsolete} (id integer)"))
            .unwrap();
        migrate_schema(
            client,
            &desired,
            &MigrationOptions {
                allow_drops: true,
                ..MigrationOptions::default()
            },
        )
        .unwrap();
        assert!(!has_relation(client, &obsolete));
        assert_eq!(exception_history(client, ledger).unwrap(), history);
        let archived = migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::Upgrade,
            None,
            &[next],
        )
        .unwrap();
        assert_eq!(archived.applied, [30]);
        assert_eq!(exception_history(client, ledger).unwrap().len(), 2);
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn rolls_back_data_expand_final_ddl_and_history_when_a_later_check_fails() {
    TestDatabase::run(|client, namespace, ledger| {
        let original = records_schema(namespace, ", note text NOT NULL");
        let expand = records_schema(namespace, ", note text NOT NULL, key text");
        let desired = records_schema(namespace, ", note text NOT NULL, key text NOT NULL");
        migrate_schema(client, &original, &MigrationOptions::default()).unwrap();
        client
            .batch_execute(&format!(
                "INSERT INTO {namespace}.records VALUES (1, 'before')"
            ))
            .unwrap();
        let change = format!("UPDATE {namespace}.records SET note = 'after', key = 'a'");
        let changed = format!(
            "SELECT EXISTS (SELECT 1 FROM {namespace}.records WHERE note = 'after' AND key = 'a')"
        );
        let predicate = format!("SELECT EXISTS (SELECT 1 FROM {namespace}.records WHERE id = 2)");
        let exceptions = [
            MigrationException {
                version: 10,
                phase: ExceptionPhase::AfterExpand,
                scope: ExceptionScope::UpgradeOnly,
                action: ExceptionAction::Sql(&change),
                check: &changed,
            },
            verify_after_reconcile(20, &predicate),
        ];
        let missing_expand = migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::Upgrade,
            None,
            &exceptions,
        );
        assert!(matches!(
            missing_expand,
            Err(Error::InvalidExceptionLedger(reason)) if reason.contains("expansion schema")
        ));
        assert_reconciled(client, &original);

        let mut phases = Vec::new();
        let rejected = migrate_with_exceptions_and_policy(
            client,
            &desired,
            &MigrationOptions::default(),
            &ExceptionOptions {
                expand: Some(&expand),
                ..ExceptionOptions::new(ledger)
            },
            &exceptions,
            |phase, plan| {
                phases.push(phase);
                let [operation] = &plan.operations[..] else {
                    panic!("expected one operation for {phase:?}");
                };
                if phase == PostgresMigrationPhase::Expansion {
                    assert_eq!(operation.action, PostgresMigrationAction::Add);
                    Ok(())
                } else {
                    assert_eq!(operation.action, PostgresMigrationAction::Alter);
                    Err(Error::MigrationPlanRejected("test final policy".into()))
                }
            },
        );
        assert_eq!(
            phases,
            [
                PostgresMigrationPhase::Expansion,
                PostgresMigrationPhase::Reconciliation
            ]
        );
        assert!(
            matches!(rejected, Err(Error::MigrationPlanRejected(reason)) if reason == "test final policy")
        );
        assert_reconciled(client, &original);
        assert!(exception_history(client, ledger).unwrap().is_empty());
        let note: String = client
            .query_one(
                &format!("SELECT note FROM {namespace}.records WHERE id = 1"),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(note, "before");

        let error = migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::Upgrade,
            Some(&expand),
            &exceptions,
        )
        .expect_err("a missing manual prerequisite must roll back the whole migration");
        assert!(
            matches!(
                error,
                Error::MigrationExceptionCheckFailed { version: 20, .. }
            ),
            "{error}"
        );

        assert_reconciled(client, &original);
        let note: String = client
            .query_one(
                &format!("SELECT note FROM {namespace}.records WHERE id = 1"),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(note, "before");
        assert!(exception_history(client, ledger).unwrap().is_empty());

        client
            .batch_execute(&format!(
                "INSERT INTO {namespace}.records VALUES (2, 'manual')"
            ))
            .unwrap();
        let report = migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::Upgrade,
            Some(&expand),
            &exceptions,
        )
        .unwrap();
        assert_eq!(report.applied, [10, 20]);
        assert_eq!(exception_history(client, ledger).unwrap().len(), 2);
        assert_reconciled(client, &desired);
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn rejects_rewriting_ledger_history_or_removing_a_declared_routine() {
    TestDatabase::run(|client, namespace, ledger| {
        let routine = format!("{namespace}.stable()");
        let desired = Schema::parse(
            &format!(
                "CREATE SCHEMA {namespace};
                 CREATE TABLE {namespace}.records (id integer PRIMARY KEY);
                 CREATE FUNCTION {routine} RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$"
            ),
            Dialect::Postgres,
        )
        .unwrap();
        let first = verify_after_reconcile(10, "SELECT true");
        migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::Upgrade,
            None,
            &[first],
        )
        .unwrap();
        let history = exception_history(client, ledger).unwrap();
        let delete_ledger = format!(
            "DELETE FROM schema_conform_internal.migration_exceptions WHERE ledger = '{ledger}'"
        );
        let drop_routine = format!("DROP FUNCTION {routine}");
        for (sql, expected) in [
            (&delete_ledger, "recorded history changed"),
            (&drop_routine, "declared routine or trigger"),
        ] {
            let second = MigrationException {
                action: ExceptionAction::Sql(sql),
                ..verify_after_reconcile(20, "SELECT true")
            };
            // Omit the archived prefix so ALTER and DELETE checks run after the
            // pending-version check against the original ledger has succeeded.
            let error = migrate(
                client,
                &desired,
                ledger,
                ExceptionMode::Upgrade,
                None,
                &[second],
            )
            .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(exception_history(client, ledger).unwrap(), history);
            let value: i32 = client
                .query_one(&format!("SELECT {routine}"), &[])
                .unwrap()
                .get(0);
            assert_eq!(value, 1);
        }
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn fresh_install_refuses_existing_managed_tables_without_creating_history() {
    TestDatabase::run(|client, namespace, ledger| {
        let desired = records_schema(namespace, "");
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {namespace};
                 CREATE TABLE {namespace}.records (id integer PRIMARY KEY);
                 INSERT INTO {namespace}.records VALUES (1)"
            ))
            .unwrap();
        let pending = verify_after_reconcile(10, "SELECT true");
        let error = migrate(
            client,
            &desired,
            ledger,
            ExceptionMode::FreshInstall,
            None,
            &[pending],
        )
        .expect_err("existing managed tables require an explicit upgrade or baseline");
        assert!(matches!(error, Error::InvalidExceptionLedger(_)), "{error}");
        assert!(exception_history(client, ledger).unwrap().is_empty());
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn baseline_requires_live_evidence_and_runs_only_the_pending_exception() {
    TestDatabase::run(|client, namespace, ledger| {
        let desired = records_schema(namespace, "");
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {namespace};
                 CREATE TABLE {namespace}.records (id integer CONSTRAINT records_pk PRIMARY KEY);"
            ))
            .unwrap();
        let historical_action = format!("INSERT INTO {namespace}.records VALUES (1)");
        let historical_check =
            format!("SELECT EXISTS (SELECT 1 FROM {namespace}.records WHERE id = 1)");
        let pending_action = format!("INSERT INTO {namespace}.records VALUES (2)");
        let pending_check =
            format!("SELECT EXISTS (SELECT 1 FROM {namespace}.records WHERE id = 2)");
        let exceptions = [
            MigrationException {
                version: 10,
                phase: ExceptionPhase::AfterReconcile,
                scope: ExceptionScope::UpgradeOnly,
                action: ExceptionAction::Sql(&historical_action),
                check: &historical_check,
            },
            MigrationException {
                version: 20,
                phase: ExceptionPhase::AfterReconcile,
                scope: ExceptionScope::AllInstalls,
                action: ExceptionAction::Sql(&pending_action),
                check: &pending_check,
            },
        ];
        let mode = ExceptionMode::BaselineThrough(10);
        let error = migrate(client, &desired, ledger, mode, None, &exceptions)
            .expect_err("unproven exception must not be baselined");
        assert!(
            matches!(
                error,
                Error::MigrationExceptionCheckFailed { version: 10, .. }
            ),
            "{error}"
        );
        assert!(exception_history(client, ledger).unwrap().is_empty());
        let original_count: i64 = client
            .query_one(&format!("SELECT count(*) FROM {namespace}.records"), &[])
            .unwrap()
            .get(0);
        assert_eq!(original_count, 0);

        client.batch_execute(&historical_action).unwrap();
        let report = migrate(client, &desired, ledger, mode, None, &exceptions).unwrap();
        assert_eq!(report.baselined, [10]);
        assert_eq!(report.applied, [20]);
        let history = exception_history(client, ledger).unwrap();
        assert!(
            history
                .iter()
                .map(|record| (record.version, record.disposition))
                .eq([
                    (10, ExceptionDisposition::Baselined),
                    (20, ExceptionDisposition::Applied),
                ])
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn concurrent_runners_apply_the_same_exception_once() {
    TestDatabase::run(|client, namespace, ledger| {
        let desired = records_schema(namespace, "");
        let insert = format!("INSERT INTO {namespace}.records VALUES (1); SELECT pg_sleep(0.1)");
        let exists = format!("SELECT EXISTS (SELECT 1 FROM {namespace}.records WHERE id = 1)");
        let exceptions = [MigrationException {
            version: 10,
            phase: ExceptionPhase::AfterReconcile,
            scope: ExceptionScope::AllInstalls,
            action: ExceptionAction::Sql(&insert),
            check: &exists,
        }];
        let both_ready = Barrier::new(2);
        let run = |mut runner: Client| {
            both_ready.wait();
            migrate(
                &mut runner,
                &desired,
                ledger,
                ExceptionMode::Upgrade,
                None,
                &exceptions,
            )
            .unwrap()
        };
        let [first, second] =
            [TestDatabase::connect(), TestDatabase::connect()].map(|mut runner| {
                runner
                    .batch_execute("SET statement_timeout = '10s'")
                    .unwrap();
                runner
            });
        let mut reports = thread::scope(|scope| {
            let first_run = scope.spawn(move || run(first));
            let second_run = scope.spawn(move || run(second));
            [first_run.join().unwrap(), second_run.join().unwrap()]
        });
        reports.sort_by_key(|report| report.applied.is_empty());
        assert_eq!(reports[0].applied, [10]);
        assert!(reports[0].already_recorded.is_empty());
        assert!(reports[1].applied.is_empty());
        assert_eq!(reports[1].already_recorded, [10]);
        assert_eq!(exception_history(client, ledger).unwrap().len(), 1);
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn transaction_control_inside_an_exception_cannot_commit_an_earlier_action() {
    TestDatabase::run(|client, namespace, ledger| {
        let desired = records_schema(namespace, "");
        let insert = format!("INSERT INTO {namespace}.records VALUES (1)");
        let first = MigrationException {
            version: 10,
            phase: ExceptionPhase::AfterReconcile,
            scope: ExceptionScope::AllInstalls,
            action: ExceptionAction::Sql(&insert),
            check: "SELECT true",
        };
        for sql in ["COMMIT; SELECT 1", "START TRANSACTION; SELECT 1"] {
            let second = MigrationException {
                version: 20,
                action: ExceptionAction::Sql(sql),
                ..first
            };
            let error = migrate(
                client,
                &desired,
                ledger,
                ExceptionMode::Upgrade,
                None,
                &[first, second],
            )
            .expect_err("exceptions must remain inside the migration transaction");
            assert!(
                matches!(error, Error::InvalidMigrationException { version: 20, .. }),
                "{error}"
            );
            assert!(!has_relation(client, &format!("{namespace}.records")));
            assert!(exception_history(client, ledger).unwrap().is_empty());
        }
    });
}
