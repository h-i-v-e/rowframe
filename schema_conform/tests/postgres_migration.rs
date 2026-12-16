#![cfg(feature = "postgres")]

use std::env;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use postgres::error::SqlState;
use postgres::{Client, NoTls};
use schema_conform::postgres::{
    DeferredPostgresObject, PostgresImplicitDrop, PostgresMigrationAction,
    PostgresMigrationOperationKind, PostgresMigrationTable, PostgresMigrationTarget, migrate,
    migrate_schema_with_policy, plan, plan_schema,
};
use schema_conform::{Dialect, Error, MigrationOptions, MigrationReport, Schema, SkippedDrop};
#[cfg(any(feature = "sqlite", feature = "mariadb"))]
use schema_conform::{Target, postgres::migrate_schema};

const TEST_DATABASE_URL: &str = "SCHEMA_CONFORM_TEST_DATABASE_URL";
static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

struct TestDatabase {
    client: Client,
    schema: String,
    outside: String,
}

impl TestDatabase {
    fn connect() -> Self {
        let url = env::var(TEST_DATABASE_URL)
            .expect("set SCHEMA_CONFORM_TEST_DATABASE_URL to a disposable PostgreSQL database");
        let client = Client::connect(&url, NoTls).expect("connect to the PostgreSQL test database");
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let schema = format!("sc_test_{:x}_{timestamp:x}_{id:x}", std::process::id());
        let outside = format!("{schema}_outside");

        Self {
            client,
            schema,
            outside,
        }
    }

    fn run(test: impl FnOnce(&mut Client, &str, &str)) {
        let mut database = Self::connect();
        test(&mut database.client, &database.schema, &database.outside);
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        if let Err(error) = self.client.batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {}, {} CASCADE",
            self.schema, self.outside
        )) {
            eprintln!("could not clean up PostgreSQL test schemas: {error}");
        }
    }
}

fn has_relation(client: &mut Client, relation: &str) -> bool {
    client
        .query_one("SELECT to_regclass($1) IS NOT NULL", &[&relation])
        .unwrap()
        .get(0)
}

fn assert_database_error(error: Error, expected: &SqlState) {
    match error {
        Error::Database { source, .. } => assert_eq!(source.code(), Some(expected)),
        other => panic!("expected PostgreSQL SQLSTATE {expected:?}, got {other:?}"),
    }
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn preserves_extension_members_in_managed_namespaces() {
    TestDatabase::run(|client, schema, _| {
        let member = format!("{schema}.extension_member");
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema};
                 CREATE TABLE {member} (id integer);
                 ALTER EXTENSION plpgsql ADD TABLE {member};
                 INSERT INTO {member} VALUES (5);"
            ))
            .unwrap();

        let desired = format!("CREATE SCHEMA {schema}; CREATE TABLE {schema}.records (id integer)");
        let preview = plan(client, &desired, true);
        let applied = migrate(client, &desired, true);
        let repeating = plan(client, &desired, true);
        let explicit = plan(client, &format!("CREATE TABLE {member} (id bigint)"), false);
        let member_value = client.query_one(&format!("SELECT id FROM {member}"), &[]);

        client
            .batch_execute(&format!("ALTER EXTENSION plpgsql DROP TABLE {member}"))
            .unwrap();
        assert_eq!(preview.unwrap().operations.len(), 1);
        assert_eq!(applied.unwrap().applied_statements, 1);
        assert!(repeating.unwrap().operations.is_empty());
        assert!(
            matches!(explicit, Err(Error::Unsupported(message)) if message.contains("extension membership"))
        );
        assert_eq!(member_value.unwrap().get::<_, i32>(0), 5);
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn previews_the_apply_order_and_reports_drops_without_changing_the_catalog() {
    use PostgresMigrationOperationKind::{DropsObject, MayScanOrRewrite, Ordinary};

    TestDatabase::run(|client, schema, _| {
        let original = format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.records (id integer NOT NULL, token text, stale text,
                 CONSTRAINT old_unique UNIQUE (token));
             CREATE INDEX old_lookup ON {schema}.records (stale);
             CREATE TABLE {schema}.retired (id integer, CONSTRAINT retired_pk PRIMARY KEY (id));
             CREATE INDEX retired_lookup ON {schema}.retired (id);
             CREATE FUNCTION {schema}.on_retired() RETURNS trigger
                 LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END;$$;
             CREATE TRIGGER on_retired BEFORE INSERT ON {schema}.retired
                 FOR EACH ROW EXECUTE FUNCTION {schema}.on_retired();"
        );
        migrate(client, &original, false).unwrap();
        client
            .batch_execute(&format!(
                "INSERT INTO {schema}.records VALUES (1, 'a', 'kept');
                 SET default_transaction_read_only = on;"
            ))
            .unwrap();
        let desired = format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.records (id bigint NOT NULL, token text NOT NULL, aux text);
             CREATE INDEX current_lookup ON {schema}.records (token);"
        );
        let preview = plan(client, &desired, false).unwrap();
        let parsed = Schema::parse(&desired, Dialect::Postgres).unwrap();
        assert_eq!(
            preview,
            plan_schema(client, &parsed, &MigrationOptions::default()).unwrap()
        );
        assert!(preview.is_complete());
        let records = format!("\"{schema}\".\"records\"");
        let expected = [
            (
                format!("ALTER TABLE {records} DROP CONSTRAINT \"old_unique\" RESTRICT"),
                DropsObject,
            ),
            (
                format!("DROP INDEX \"{schema}\".\"old_lookup\" RESTRICT"),
                DropsObject,
            ),
            (
                format!("ALTER TABLE {records} ALTER COLUMN \"id\" TYPE bigint"),
                MayScanOrRewrite,
            ),
            (
                format!("ALTER TABLE {records} ALTER COLUMN \"token\" SET NOT NULL"),
                MayScanOrRewrite,
            ),
            (
                format!("ALTER TABLE {records} ADD COLUMN \"aux\" text"),
                Ordinary,
            ),
            (
                format!("CREATE INDEX \"current_lookup\" ON {records} (\"token\" ASC NULLS LAST)"),
                MayScanOrRewrite,
            ),
        ];
        assert!(
            preview
                .operations
                .iter()
                .map(|op| (&op.sql, op.kind))
                .eq(expected.iter().map(|(sql, kind)| (sql, *kind)))
        );
        assert_eq!(
            preview.operations[0].implicit_drops,
            [PostgresImplicitDrop::Index {
                schema: schema.to_owned(),
                table: "records".to_owned(),
                name: "old_unique".to_owned(),
            }]
        );
        assert_eq!(
            preview.skipped_drops,
            [
                SkippedDrop::Table {
                    schema: schema.to_owned(),
                    table: "retired".to_owned()
                },
                SkippedDrop::Column {
                    schema: schema.to_owned(),
                    table: "records".to_owned(),
                    column: "stale".to_owned()
                },
            ]
        );
        let with_drops = plan(client, &desired, true).unwrap();
        assert!(with_drops.skipped_drops.is_empty());
        let drop_table = with_drops
            .operations
            .iter()
            .find(|op| op.sql.starts_with("DROP TABLE"))
            .unwrap();
        assert_eq!(
            drop_table.target,
            PostgresMigrationTarget::Tables(vec![PostgresMigrationTable {
                schema: schema.to_owned(),
                name: "retired".to_owned(),
            }])
        );
        assert!(
            drop_table
                .implicit_drops
                .contains(&PostgresImplicitDrop::Trigger {
                    schema: schema.to_owned(),
                    table: "retired".to_owned(),
                    name: "on_retired".to_owned(),
                })
        );
        assert!(
            drop_table
                .implicit_drops
                .contains(&PostgresImplicitDrop::Constraint {
                    schema: schema.to_owned(),
                    table: "retired".to_owned(),
                    name: "retired_pk".to_owned(),
                })
        );
        for name in ["retired_pk", "retired_lookup"] {
            assert!(
                drop_table
                    .implicit_drops
                    .contains(&PostgresImplicitDrop::Index {
                        schema: schema.to_owned(),
                        table: "retired".to_owned(),
                        name: name.to_owned(),
                    })
            );
        }
        assert!(
            with_drops
                .operations
                .iter()
                .any(|op| op.sql.contains("DROP COLUMN \"stale\""))
        );

        assert!(has_relation(client, &format!("{schema}.old_lookup")));
        assert!(has_relation(client, &format!("{schema}.old_unique")));
        assert!(has_relation(client, &format!("{schema}.retired")));
        assert!(!has_relation(client, &format!("{schema}.current_lookup")));
        let row = client
            .query_one(&format!("SELECT id, stale FROM {schema}.records"), &[])
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 1);
        assert_eq!(row.get::<_, &str>(1), "kept");

        client
            .batch_execute("SET default_transaction_read_only = off")
            .unwrap();
        let report = migrate(client, &desired, false).unwrap();
        assert_eq!(report.applied_statements, preview.operations.len());
        assert_eq!(report.skipped_drops, preview.skipped_drops);
        assert!(plan(client, &desired, false).unwrap().operations.is_empty());
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn plan_policy_sees_the_locked_plan_before_any_declarative_ddl() {
    TestDatabase::run(|client, namespace, _| {
        let table = format!("{namespace}.records");
        let sequence = format!("{namespace}.records_legacy_id_seq");
        migrate(
            client,
            &format!(
                "CREATE SCHEMA {namespace};
                 CREATE TABLE {table} (id integer, legacy_id serial);"
            ),
            false,
        )
        .unwrap();
        let desired = Schema::parse(
            &format!(
                "CREATE SCHEMA {namespace};
                 CREATE TABLE {table} (id integer);
                 CREATE FUNCTION {namespace}.touch() RETURNS trigger
                     LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END;$$;
                 CREATE TRIGGER touch BEFORE INSERT ON {table}
                     FOR EACH ROW EXECUTE FUNCTION {namespace}.touch();"
            ),
            Dialect::Postgres,
        )
        .unwrap();
        let options = MigrationOptions {
            allow_drops: true,
            ..MigrationOptions::default()
        };
        let preview = plan_schema(client, &desired, &options).unwrap();
        let pid: i32 = client
            .query_one("SELECT pg_backend_pid()", &[])
            .unwrap()
            .get(0);
        let url = env::var(TEST_DATABASE_URL).unwrap();
        let mut observer = Client::connect(&url, NoTls).unwrap();

        let error = migrate_schema_with_policy(client, &desired, &options, |actual| {
            assert_eq!(actual, &preview);
            assert!(!actual.is_complete());
            assert_eq!(actual.deferred_native_objects.len(), 2);
            let [drop] = &actual.operations[..] else {
                panic!(
                    "expected one planned operation, got {:?}",
                    actual.operations
                );
            };
            assert_eq!(drop.action, PostgresMigrationAction::Drop);
            assert_eq!(
                drop.target,
                PostgresMigrationTarget::Column {
                    table: PostgresMigrationTable {
                        schema: namespace.into(),
                        name: "records".into()
                    },
                    name: "legacy_id".into(),
                }
            );
            assert!(
                drop.implicit_drops
                    .contains(&PostgresImplicitDrop::Sequence {
                        schema: namespace.into(),
                        table: "records".into(),
                        name: "records_legacy_id_seq".into(),
                    })
            );
            let advisory_locked: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT FROM pg_locks
                      WHERE pid = $1 AND locktype = 'advisory' AND granted)",
                    &[&pid],
                )
                .unwrap()
                .get(0);
            assert!(advisory_locked);
            assert!(has_relation(&mut observer, &sequence));
            let mut competing = observer.transaction().unwrap();
            let conflict = competing
                .batch_execute(&format!(
                    "LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE NOWAIT"
                ))
                .unwrap_err();
            assert_eq!(conflict.code(), Some(&SqlState::LOCK_NOT_AVAILABLE));
            competing.rollback().unwrap();
            Err(Error::MigrationPlanRejected("test policy".into()))
        })
        .unwrap_err();
        assert!(matches!(error, Error::MigrationPlanRejected(reason) if reason == "test policy"));
        assert!(has_relation(client, &sequence));
        assert_eq!(plan_schema(client, &desired, &options).unwrap(), preview);

        migrate_schema_with_policy(client, &desired, &options, |actual| {
            assert_eq!(actual, &preview);
            Ok(())
        })
        .unwrap();
        assert!(!has_relation(client, &sequence));
        let mut checked_no_op = false;
        let report = migrate_schema_with_policy(client, &desired, &options, |actual| {
            assert!(actual.operations.is_empty());
            checked_no_op = true;
            Ok(())
        })
        .unwrap();
        assert!(checked_no_op);
        assert_eq!(report.applied_statements, 0);
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn preview_exposes_native_objects_whose_reconciliation_is_deferred() {
    TestDatabase::run(|client, schema, _| {
        let desired = format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.records (id integer);
             CREATE FUNCTION {schema}.check_new() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN RETURN NEW; END $$;
             CREATE PROCEDURE {schema}.reset_ids() LANGUAGE sql AS $$
                 UPDATE {schema}.records SET id = 0 $$;
             CREATE TRIGGER check_record BEFORE INSERT ON {schema}.records
                 FOR EACH ROW EXECUTE FUNCTION {schema}.check_new();"
        );
        let preview = plan(client, &desired, false).unwrap();
        assert!(!preview.is_complete());
        assert_eq!(preview.operations.len(), 2);
        assert_eq!(
            preview.deferred_native_objects,
            [
                DeferredPostgresObject::Function {
                    signature: format!("\"{schema}\".\"check_new\"()")
                },
                DeferredPostgresObject::Procedure {
                    signature: format!("\"{schema}\".\"reset_ids\"()")
                },
                DeferredPostgresObject::Trigger {
                    schema: schema.to_owned(),
                    table: "records".to_owned(),
                    name: "check_record".to_owned(),
                },
            ]
        );
        assert!(!has_relation(client, &format!("{schema}.records")));
        migrate(client, &desired, false).unwrap();
        let next = plan(client, &desired, false).unwrap();
        assert!(next.operations.is_empty());
        assert_eq!(
            next.deferred_native_objects,
            preview.deferred_native_objects
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn reconciles_routines_and_triggers_with_overloads_and_transactional_replacement() {
    TestDatabase::run(|client, schema, _| {
        let desired = |amount, return_type, event| {
            format!(
                "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.items (id integer);
             CREATE FUNCTION {schema}.adjust(x int) RETURNS {return_type} LANGUAGE sql AS $body$
                SELECT (x + {amount})::{return_type}
             $body$;
             CREATE FUNCTION {schema}.adjust(x text) RETURNS text LANGUAGE sql AS $$ SELECT x $$;
             CREATE FUNCTION {schema}.read_items() RETURNS TABLE (id integer)
             LANGUAGE sql STABLE COST 2 BEGIN ATOMIC SELECT items.id FROM items; END;
             CREATE PROCEDURE {schema}.save(x int) LANGUAGE plpgsql AS $$
                BEGIN INSERT INTO {schema}.items VALUES (x); END
             $$;
             CREATE FUNCTION {schema}.adjust_row() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN NEW.id := {schema}.adjust(NEW.id); RETURN NEW; END
             $$;
             CREATE TRIGGER adjust_item BEFORE {event} ON {schema}.items
             FOR EACH ROW EXECUTE FUNCTION {schema}.adjust_row();"
            )
        };
        let initial = desired(1, "integer", "INSERT");
        migrate(client, &initial, false).unwrap();
        client
            .batch_execute(&format!("CALL {schema}.save(3)"))
            .unwrap();
        let value: i32 = client
            .query_one(&format!("SELECT id FROM {schema}.items"), &[])
            .unwrap()
            .get(0);
        assert_eq!(value, 4);
        assert_eq!(
            migrate(client, &initial, false).unwrap(),
            MigrationReport::default()
        );

        client
            .batch_execute(&format!(
                "REVOKE EXECUTE ON FUNCTION {schema}.adjust(integer) FROM PUBLIC;
             GRANT EXECUTE ON FUNCTION {schema}.adjust(integer) TO pg_read_all_data;
             COMMENT ON FUNCTION {schema}.adjust(integer) IS 'owner''s note';",
            ))
            .unwrap();
        let changed = desired(5, "bigint", "INSERT OR UPDATE");
        migrate(client, &changed, false).unwrap();
        let row = client
            .query_one(
                &format!("SELECT {schema}.adjust(4), {schema}.adjust('still here'::text)"),
                &[],
            )
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), 9);
        assert_eq!(row.get::<_, &str>(1), "still here");
        let row = client.query_one(&format!(
            "SELECT has_function_privilege('pg_read_all_data', '{schema}.adjust(integer)', 'EXECUTE'),
                    obj_description('{schema}.adjust(integer)'::regprocedure, 'pg_proc')"
        ), &[]).unwrap();
        assert!(row.get::<_, bool>(0));
        assert_eq!(row.get::<_, &str>(1), "owner's note");
        client
            .batch_execute(&format!("UPDATE {schema}.items SET id = 5"))
            .unwrap();
        let value: i32 = client
            .query_one(&format!("SELECT id FROM {schema}.read_items()"), &[])
            .unwrap()
            .get(0);
        assert_eq!(value, 10);
        assert_eq!(
            migrate(client, &changed, false).unwrap(),
            MigrationReport::default()
        );

        let invalid = desired(9, "bigint", "INSERT").replace("adjust_row();", "missing();");
        assert!(migrate(client, &invalid, false).is_err());
        let value: i64 = client
            .query_one(&format!("SELECT {schema}.adjust(4)"), &[])
            .unwrap()
            .get(0);
        assert_eq!(value, 9);
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn reconciles_trigger_arguments_without_changing_their_postgres_values() {
    TestDatabase::run(|client, schema, _| {
        let desired = format!(
            r"CREATE SCHEMA {schema};
             CREATE TABLE {schema}.items (id integer, label text);
             CREATE FUNCTION {schema}.capture_args() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN NEW.label := array_to_string(TG_ARGV, '|'); RETURN NEW; END
             $$;
             CREATE TRIGGER capture BEFORE INSERT ON {schema}.items FOR EACH ROW
                 WHEN (NEW.id IS NOT NULL) EXECUTE PROCEDURE {schema}.capture_args(
                     'one''s', E'c:\\work', $argument$λ, ); --$argument$, E'caf\u00E9', 0012
                 );"
        );
        migrate(client, &desired, false).unwrap();
        let insert = format!("INSERT INTO {schema}.items (id) VALUES (1) RETURNING label");
        let label: String = client.query_one(&insert, &[]).unwrap().get(0);
        assert_eq!(label, r"one's|c:\work|λ, ); --|café|12");
        assert_eq!(
            migrate(client, &desired, false).unwrap(),
            MigrationReport::default()
        );
        client
            .batch_execute(&format!(
                "COMMENT ON TRIGGER capture ON {schema}.items IS 'argument audit';"
            ))
            .unwrap();

        let changed = desired.replace("'one''s'", "'two''s'");
        assert_eq!(
            migrate(client, &changed, false).unwrap().applied_statements,
            3
        );
        let label: String = client.query_one(&insert, &[]).unwrap().get(0);
        assert_eq!(label, r"two's|c:\work|λ, ); --|café|12");
        let comment: String = client
            .query_one(
                "SELECT obj_description(oid, 'pg_trigger') FROM pg_trigger
                  WHERE tgname = 'capture' AND tgrelid = to_regclass($1)",
                &[&format!("{schema}.items")],
            )
            .unwrap()
            .get(0);
        assert_eq!(comment, "argument audit");
        assert_eq!(
            migrate(client, &changed, false).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[cfg(any(feature = "sqlite", feature = "mariadb"))]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn applies_and_reapplies_native_sqlite_and_mariadb_sources() {
    TestDatabase::run(|client, prefix, _| {
        let options = MigrationOptions::default();
        for (suffix, dialect, identity) in [
            #[cfg(feature = "sqlite")]
            (
                "sqlite",
                Dialect::Sqlite,
                "INTEGER PRIMARY KEY AUTOINCREMENT",
            ),
            #[cfg(feature = "mariadb")]
            (
                "mariadb",
                Dialect::MariaDb,
                "BIGINT AUTO_INCREMENT PRIMARY KEY",
            ),
        ] {
            let table = format!("{prefix}_{suffix}");
            let schema = Schema::parse(
                &format!("CREATE TABLE {table} (id {identity}, label TEXT NOT NULL UNIQUE, day DATE DEFAULT CURRENT_DATE)"),
                dialect,
            )
            .unwrap();
            schema.validate_for(&[Target::Postgres], &options).unwrap();
            assert!(
                migrate_schema(client, &schema, &options)
                    .unwrap()
                    .applied_statements
                    > 0
            );
            let row = client.query_one(
                &format!("INSERT INTO public.{table} (label) VALUES ('new') RETURNING id, day = CURRENT_DATE"),
                &[],
            ).unwrap();
            assert_eq!(row.get::<_, i64>(0), 1);
            assert!(row.get::<_, bool>(1));
            assert_eq!(
                migrate_schema(client, &schema, &options).unwrap(),
                MigrationReport::default()
            );
            client
                .batch_execute(&format!("DROP TABLE public.{table}"))
                .unwrap();
        }
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn preserves_numeric_default_scale_and_rejects_sized_casts() {
    TestDatabase::run(|client, schema, _| {
        let desired = format!(
            "CREATE SCHEMA {schema}; CREATE TABLE {schema}.defaults (
                amount numeric DEFAULT -2.00e-2,
                priority smallint DEFAULT -1
            );"
        );
        migrate(client, &desired, false).unwrap();
        assert_eq!(
            migrate(client, &desired, false).unwrap().applied_statements,
            0
        );

        let row = client
            .query_one(
                &format!(
                    "INSERT INTO {schema}.defaults DEFAULT VALUES RETURNING scale(amount), priority"
                ),
                &[],
            )
            .unwrap();
        assert_eq!(row.get::<_, i32>(0), 4);
        assert_eq!(row.get::<_, i16>(1), -1);

        let unsupported = format!(
            "CREATE TABLE {schema}.sized (label varchar(2) DEFAULT CAST('abc' AS varchar(2)));"
        );
        assert!(matches!(
            migrate(client, &unsupported, false),
            Err(Error::Unsupported(_))
        ));
        assert!(!has_relation(client, &format!("{schema}.sized")));
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn leaves_an_existing_caller_transaction_open() {
    TestDatabase::run(|client, schema, _| {
        let original =
            format!("CREATE SCHEMA {schema}; CREATE TABLE {schema}.records (id integer);");
        migrate(client, &original, false).unwrap();
        client
            .batch_execute(&format!(
                "BEGIN; SET LOCAL extra_float_digits = 0; INSERT INTO {schema}.records VALUES (1);"
            ))
            .unwrap();

        let desired = format!("CREATE TABLE {schema}.records (id integer, label text);");
        assert!(matches!(
            migrate(client, &desired, false),
            Err(Error::ActiveTransaction)
        ));
        assert!(matches!(
            plan(client, &desired, false),
            Err(Error::ActiveTransaction)
        ));
        let digits: String = client
            .query_one("SHOW extra_float_digits", &[])
            .unwrap()
            .get(0);
        assert_eq!(digits, "0");
        let count = |client: &mut Client| -> i64 {
            client
                .query_one(&format!("SELECT COUNT(*) FROM {schema}.records"), &[])
                .unwrap()
                .get(0)
        };
        assert_eq!(count(client), 1);
        client.batch_execute("ROLLBACK").unwrap();
        assert_eq!(count(client), 0);
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn rejects_a_table_replaced_while_waiting_to_drop_it() {
    TestDatabase::run(|client, schema, outside| {
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema}; CREATE SCHEMA {outside};
             CREATE TABLE {schema}.retired (id integer);
             INSERT INTO {schema}.retired VALUES (1);"
            ))
            .unwrap();
        let oid: u32 = client
            .query_one(
                "SELECT $1::text::regclass::oid",
                &[&format!("{schema}.retired")],
            )
            .unwrap()
            .get(0);

        thread::scope(|scope| {
            let mut actor = client.transaction().unwrap();
            actor
                .batch_execute(&format!(
                    "LOCK TABLE {schema}.retired IN ACCESS EXCLUSIVE MODE"
                ))
                .unwrap();

            let (send_pid, receive_pid) = std::sync::mpsc::channel();
            let worker = scope.spawn(move || {
                let mut database = TestDatabase::connect();
                let worker = &mut database.client;
                worker.batch_execute("SET lock_timeout = '10s'").unwrap();
                let pid: i32 = worker
                    .query_one("SELECT pg_backend_pid()", &[])
                    .unwrap()
                    .get(0);
                send_pid.send(pid).unwrap();
                migrate(worker, &format!("CREATE SCHEMA {schema};"), true)
            });
            let pid = receive_pid.recv_timeout(Duration::from_secs(5)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let waiting: bool = actor.query_one(
                    "SELECT EXISTS(SELECT FROM pg_locks WHERE pid = $1 AND relation = $2 AND NOT granted)",
                    &[&pid, &oid],
                ).unwrap().get(0);
                if waiting {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "migration never waited for the table lock"
                );
                thread::sleep(Duration::from_millis(10));
            }

            actor
                .batch_execute(&format!(
                    "ALTER TABLE {schema}.retired SET SCHEMA {outside};
                 CREATE TABLE {schema}.retired (id integer);
                 INSERT INTO {schema}.retired VALUES (999);"
                ))
                .unwrap();
            actor.commit().unwrap();
            assert!(matches!(
                worker.join().unwrap(),
                Err(Error::ConcurrentSchemaChange)
            ));
        });

        for (namespace, expected) in [(schema, 999_i32), (outside, 1)] {
            let id: i32 = client
                .query_one(&format!("SELECT id FROM {namespace}.retired"), &[])
                .unwrap()
                .get(0);
            assert_eq!(id, expected);
        }
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn migration_catalog_preserves_foreign_keys_indexes_and_epoch_defaults() {
    TestDatabase::run(|client, schema, _| {
        let desired = format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.parent (id INTEGER PRIMARY KEY);
             CREATE TABLE {schema}.child (
                 parent_id INTEGER REFERENCES {schema}.parent (id) ON DELETE SET NULL,
                 created_at BIGINT DEFAULT (EXTRACT(EPOCH FROM CURRENT_TIMESTAMP))::bigint
             );
             CREATE INDEX child_parent_idx ON {schema}.child (parent_id);"
        );
        client.batch_execute(&desired).unwrap();
        assert_eq!(
            migrate(client, &desired, false).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn migration_catalog_rejects_unsupported_modern_options() {
    TestDatabase::run(|client, schema, _| {
        let version: i32 = client
            .query_one("SELECT current_setting('server_version_num')::integer", &[])
            .unwrap()
            .get(0);
        if version < 150000 {
            return;
        }
        let desired = format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.parent (tenant INTEGER, id INTEGER, PRIMARY KEY (tenant, id));
             CREATE TABLE {schema}.child (tenant INTEGER, parent_id INTEGER);"
        );
        client.batch_execute(&desired).unwrap();
        for (sql, name) in [
            (
                format!(
                    "ALTER TABLE {schema}.child ADD CONSTRAINT partial_delete
                     FOREIGN KEY (tenant, parent_id) REFERENCES {schema}.parent (tenant, id)
                     ON DELETE SET NULL (parent_id)"
                ),
                "partial_delete",
            ),
            (
                format!(
                    "CREATE UNIQUE INDEX non_distinct ON {schema}.child (parent_id) NULLS NOT DISTINCT"
                ),
                "non_distinct",
            ),
        ] {
            client.batch_execute(&sql).unwrap();
            let error = plan(client, &desired, false).unwrap_err();
            assert!(
                matches!(&error, Error::Unsupported(reason) if reason.contains(name)),
                "{error}"
            );
            if name == "partial_delete" {
                client
                    .batch_execute(&format!(
                        "ALTER TABLE {schema}.child DROP CONSTRAINT {name}"
                    ))
                    .unwrap();
            }
        }
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn creates_schema_with_generated_ids_constraints_and_cyclic_foreign_keys() {
    TestDatabase::run(|client, schema, _| {
        let desired = format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.department (
                 id SERIAL PRIMARY KEY,
                 chair_id INTEGER,
                 code TEXT UNIQUE,
                 CONSTRAINT department_chair_fkey
                     FOREIGN KEY (chair_id) REFERENCES {schema}.employee (id)
             );
             CREATE TABLE {schema}.employee (
                 id INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
                 department_id INTEGER REFERENCES {schema}.department (id),
                 email TEXT NOT NULL,
                 CONSTRAINT employee_email_key UNIQUE (email)
             );
             CREATE INDEX employee_department_idx
                 ON {schema}.employee USING btree (department_id);"
        );

        let report = migrate(client, &desired, false).unwrap();
        assert!(report.applied_statements > 0);
        assert!(report.skipped_drops.is_empty());

        let department_id: i32 = client
            .query_one(
                &format!("INSERT INTO {schema}.department (code) VALUES ('R&D') RETURNING id"),
                &[],
            )
            .unwrap()
            .get(0);
        let employee_id: i32 = client
            .query_one(
                &format!(
                    "INSERT INTO {schema}.employee (department_id, email)
                     VALUES ($1, 'chair@example.com') RETURNING id"
                ),
                &[&department_id],
            )
            .unwrap()
            .get(0);
        let updated = client
            .execute(
                &format!("UPDATE {schema}.department SET chair_id = $1 WHERE id = $2"),
                &[&employee_id, &department_id],
            )
            .unwrap();
        assert_eq!(updated, 1);

        let bad_department = client
            .execute(
                &format!("INSERT INTO {schema}.department (code) VALUES ('R&D')"),
                &[],
            )
            .unwrap_err();
        assert_eq!(bad_department.code(), Some(&SqlState::UNIQUE_VIOLATION));

        let bad_email = client
            .execute(
                &format!("INSERT INTO {schema}.employee (email) VALUES ('chair@example.com')"),
                &[],
            )
            .unwrap_err();
        assert_eq!(bad_email.code(), Some(&SqlState::UNIQUE_VIOLATION));
        assert_eq!(
            bad_email.as_db_error().unwrap().constraint(),
            Some("employee_email_key")
        );

        let bad_chair = client
            .execute(
                &format!("UPDATE {schema}.department SET chair_id = -1 WHERE id = $1"),
                &[&department_id],
            )
            .unwrap_err();
        assert_eq!(bad_chair.code(), Some(&SqlState::FOREIGN_KEY_VIOLATION));
        assert_eq!(
            bad_chair.as_db_error().unwrap().constraint(),
            Some("department_chair_fkey")
        );

        let bad_department_id = client
            .execute(
                &format!(
                    "INSERT INTO {schema}.employee (department_id, email)
                     VALUES (-1, 'employee@example.com')"
                ),
                &[],
            )
            .unwrap_err();
        assert_eq!(
            bad_department_id.code(),
            Some(&SqlState::FOREIGN_KEY_VIOLATION)
        );

        let method: String = client
            .query_one(
                "SELECT am.amname
                 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 JOIN pg_am am ON am.oid = c.relam
                 WHERE n.nspname = $1 AND c.relname = 'employee_department_idx'",
                &[&schema],
            )
            .unwrap()
            .get(0);
        assert_eq!(method, "btree");
        assert_eq!(
            migrate(client, &desired, false).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn applies_additive_type_and_constraint_changes_without_losing_rows() {
    TestDatabase::run(|client, schema, _| {
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema};
                 CREATE TABLE {schema}.stock (
                     id INTEGER PRIMARY KEY,
                     label TEXT,
                     quantity INTEGER NOT NULL,
                     CONSTRAINT stock_quantity_key UNIQUE (quantity)
                 );
                 INSERT INTO {schema}.stock VALUES (1, 'Apples', 10), (2, 'Pears', 20);"
            ))
            .unwrap();

        let desired = format!(
            "CREATE TABLE {schema}.stock (
                 id INTEGER PRIMARY KEY,
                 label TEXT NOT NULL,
                 quantity BIGINT NOT NULL,
                 priority INTEGER DEFAULT 7 NOT NULL,
                 CONSTRAINT stock_label_key UNIQUE (label)
             );"
        );
        let report = migrate(client, &desired, false).unwrap();
        assert!(report.applied_statements > 0);
        assert!(report.skipped_drops.is_empty());

        let rows: Vec<(i32, String, i64, i32)> = client
            .query(
                &format!("SELECT id, label, quantity, priority FROM {schema}.stock ORDER BY id"),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect();
        assert_eq!(
            rows,
            [(1, "Apples".into(), 10, 7), (2, "Pears".into(), 20, 7)]
        );

        client
            .execute(
                &format!(
                    "INSERT INTO {schema}.stock (id, label, quantity) VALUES (3, 'Limes', 10)"
                ),
                &[],
            )
            .unwrap();
        let duplicate_label = client
            .execute(
                &format!(
                    "INSERT INTO {schema}.stock (id, label, quantity) VALUES (4, 'Apples', 30)"
                ),
                &[],
            )
            .unwrap_err();
        assert_eq!(duplicate_label.code(), Some(&SqlState::UNIQUE_VIOLATION));
        let missing_label = client
            .execute(
                &format!("INSERT INTO {schema}.stock (id, quantity) VALUES (4, 30)"),
                &[],
            )
            .unwrap_err();
        assert_eq!(missing_label.code(), Some(&SqlState::NOT_NULL_VIOLATION));
        assert_eq!(
            migrate(client, &desired, false).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn reports_disabled_drops_and_restricts_enabled_drops_to_declared_scope() {
    TestDatabase::run(|client, schema, outside| {
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema};
                 CREATE SCHEMA {outside};
                 CREATE TABLE {schema}.kept (id INTEGER PRIMARY KEY, old_column TEXT);
                 CREATE TABLE {schema}.retired (id INTEGER PRIMARY KEY);
                 CREATE TABLE {outside}.mentioned (id INTEGER PRIMARY KEY);
                 CREATE TABLE {outside}.unmentioned (id INTEGER PRIMARY KEY);
                 CREATE VIEW {outside}.retired_view AS SELECT id FROM {schema}.retired;
                 CREATE VIEW {outside}.kept_view AS SELECT old_column FROM {schema}.kept;
                 INSERT INTO {schema}.kept VALUES (1, 'keep until allowed');
                 INSERT INTO {outside}.unmentioned VALUES (42);"
            ))
            .unwrap();

        let desired = format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.kept (id INTEGER PRIMARY KEY);
             CREATE TABLE {outside}.mentioned (id INTEGER PRIMARY KEY);"
        );

        let report = migrate(client, &desired, false).unwrap();
        assert_eq!(report.applied_statements, 0);
        assert_eq!(report.skipped_drops.len(), 2);
        assert!(report.skipped_drops.contains(&SkippedDrop::Table {
            schema: schema.into(),
            table: "retired".into(),
        }));
        assert!(report.skipped_drops.contains(&SkippedDrop::Column {
            schema: schema.into(),
            table: "kept".into(),
            column: "old_column".into(),
        }));
        let retained: String = client
            .query_one(&format!("SELECT old_column FROM {schema}.kept"), &[])
            .unwrap()
            .get(0);
        assert_eq!(retained, "keep until allowed");

        assert_database_error(
            migrate(client, &desired, true).unwrap_err(),
            &SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        );
        assert!(has_relation(client, &format!("{schema}.retired")));
        assert!(has_relation(client, &format!("{outside}.retired_view")));

        client
            .batch_execute(&format!("DROP VIEW {outside}.retired_view"))
            .unwrap();
        assert_database_error(
            migrate(client, &desired, true).unwrap_err(),
            &SqlState::DEPENDENT_OBJECTS_STILL_EXIST,
        );
        assert!(has_relation(client, &format!("{schema}.retired")));
        assert!(has_relation(client, &format!("{outside}.kept_view")));

        client
            .batch_execute(&format!("DROP VIEW {outside}.kept_view"))
            .unwrap();
        let report = migrate(client, &desired, true).unwrap();
        assert!(report.applied_statements > 0);
        assert!(report.skipped_drops.is_empty());
        assert!(!has_relation(client, &format!("{schema}.retired")));
        let kept = client
            .query_one(&format!("SELECT * FROM {schema}.kept"), &[])
            .unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept.get::<_, i32>(0), 1);
        let unmentioned: i32 = client
            .query_one(&format!("SELECT id FROM {outside}.unmentioned"), &[])
            .unwrap()
            .get(0);
        assert_eq!(unmentioned, 42);
        assert_eq!(
            migrate(client, &desired, true).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn rolls_back_all_changes_when_existing_rows_violate_new_constraint() {
    TestDatabase::run(|client, schema, _| {
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema};
                 CREATE TABLE {schema}.items (
                     id INTEGER PRIMARY KEY,
                     code TEXT NOT NULL,
                     old_value INTEGER,
                     CONSTRAINT items_old_value_key UNIQUE (old_value)
                 );
                 INSERT INTO {schema}.items VALUES (1, 'duplicate', 10), (2, 'duplicate', 20);"
            ))
            .unwrap();

        let desired = format!(
            "CREATE TABLE {schema}.items (
                 id INTEGER PRIMARY KEY,
                 code TEXT NOT NULL,
                 old_value INTEGER,
                 new_value TEXT,
                 CONSTRAINT items_code_key UNIQUE (code)
             );"
        );
        assert_database_error(
            migrate(client, &desired, false).unwrap_err(),
            &SqlState::UNIQUE_VIOLATION,
        );

        let rows = client
            .query(&format!("SELECT * FROM {schema}.items ORDER BY id"), &[])
            .unwrap();
        assert_eq!(rows.len(), 2);
        for (row, (id, old_value)) in rows.iter().zip([(1, 10), (2, 20)]) {
            assert_eq!(row.len(), 3);
            assert_eq!(row.get::<_, i32>(0), id);
            assert_eq!(row.get::<_, &str>(1), "duplicate");
            assert_eq!(row.get::<_, i32>(2), old_value);
        }
        let duplicate_old_value = client
            .execute(
                &format!("INSERT INTO {schema}.items VALUES (3, 'different', 10)"),
                &[],
            )
            .unwrap_err();
        assert_eq!(
            duplicate_old_value.code(),
            Some(&SqlState::UNIQUE_VIOLATION)
        );
        assert_eq!(
            duplicate_old_value.as_db_error().unwrap().constraint(),
            Some("items_old_value_key")
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn rejects_dml_before_mutating_the_database() {
    TestDatabase::run(|client, schema, _| {
        let desired = format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.items (id INTEGER PRIMARY KEY);
             INSERT INTO {schema}.items VALUES (1);"
        );
        let error = migrate(client, &desired, true).unwrap_err();
        assert!(matches!(error, Error::Unsupported(_)), "{error:?}");
        let schema_exists: bool = client
            .query_one(
                "SELECT EXISTS (SELECT FROM pg_namespace WHERE nspname = $1)",
                &[&schema],
            )
            .unwrap()
            .get(0);
        assert!(!schema_exists);
    });
}
