#![cfg(feature = "mariadb")]

use std::env;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use mysql::prelude::Queryable;
use mysql::{Conn, Opts};
use schema_conform::mariadb::{SourceDialect, migrate, migrate_schema};
use schema_conform::{
    Dialect, Error, MariaDbOptions, MariaDbUnboundedNumeric, MigrationOptions, MigrationReport,
    Schema, SkippedDrop, Target,
};

const TEST_DATABASE_URL: &str = "SCHEMA_CONFORM_TEST_MARIADB_URL";
static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

struct TestDatabase {
    connection: Conn,
    name: String,
}

impl TestDatabase {
    fn connect() -> Conn {
        let url = env::var(TEST_DATABASE_URL)
            .expect("set SCHEMA_CONFORM_TEST_MARIADB_URL to a disposable MariaDB server");
        let options = Opts::from_url(&url).expect("parse the MariaDB test URL");
        Conn::new(options).expect("connect to the MariaDB test server")
    }

    fn run(test: impl FnOnce(&mut Conn, &str)) {
        let mut connection = Self::connect();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let name = format!("sc_test_{:x}_{timestamp:x}_{id:x}", std::process::id());
        connection
            .query_drop(format!("CREATE DATABASE `{name}` CHARACTER SET utf8mb4"))
            .expect("create a disposable MariaDB database");
        let mut database = Self { connection, name };
        database
            .connection
            .select_db(&database.name)
            .expect("select the disposable MariaDB database");
        test(&mut database.connection, &database.name);
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        let _ = self.connection.query_drop("ROLLBACK");
        if let Err(error) = self
            .connection
            .query_drop(format!("DROP DATABASE `{}`", self.name))
        {
            eprintln!("could not clean up MariaDB test database: {error}");
        }
    }
}

fn has_table(connection: &mut Conn, table: &str) -> bool {
    connection
        .exec_first(
            "SELECT EXISTS (SELECT 1 FROM information_schema.TABLES
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?)",
            (table,),
        )
        .unwrap()
        .unwrap()
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn reconciles_native_functions_procedures_and_compound_triggers() {
    TestDatabase::run(|connection, _| {
        let desired = |add, multiply| {
            format!(
                "CREATE TABLE items (id INT NOT NULL PRIMARY KEY);
             CREATE FUNCTION adjust(x INT) RETURNS INT DETERMINISTIC RETURN x + {add};
             CREATE DEFINER=CURRENT_USER FUNCTION label(x VARCHAR(20)) RETURNS VARCHAR(30)
                RETURN CONCAT(x, '\\nnext');
             CREATE PROCEDURE save(IN x INT) BEGIN
                 INSERT INTO items VALUES (x);
             END;
             CREATE TRIGGER adjust_item BEFORE INSERT ON items FOR EACH ROW
             BEGIN
                IF NEW.id > 0 THEN SET NEW.id = adjust(NEW.id); END IF;
                SET NEW.id = NEW.id * {multiply};
             END;"
            )
        };
        let initial = desired(1, 2);
        let schema = Schema::parse(&initial, Dialect::MariaDb).unwrap();
        migrate_schema(connection, &schema, &MigrationOptions::default()).unwrap();
        connection.query_drop("CALL save(2)").unwrap();
        assert_eq!(
            connection
                .query_first::<i32, _>("SELECT id FROM items")
                .unwrap(),
            Some(6)
        );
        assert_eq!(
            migrate(connection, &initial, SourceDialect::MariaDb, false).unwrap(),
            MigrationReport::default()
        );
        assert_eq!(
            connection
                .query_first::<String, _>("SELECT label('line')")
                .unwrap()
                .as_deref(),
            Some("line\nnext")
        );
        connection.query_drop(
            "CREATE TRIGGER last_item BEFORE INSERT ON items FOR EACH ROW SET NEW.id = NEW.id + 100"
        ).unwrap();

        let changed = desired(5, 3).replace("VALUES (x)", "VALUES (x + 1)");
        assert_eq!(
            migrate(connection, &changed, SourceDialect::MariaDb, false)
                .unwrap()
                .applied_statements,
            3
        );
        connection.query_drop("CALL save(2)").unwrap();
        assert_eq!(
            connection
                .query_first::<i32, _>("SELECT MAX(id) FROM items")
                .unwrap(),
            Some(124)
        );
        assert_eq!(
            migrate(connection, &changed, SourceDialect::MariaDb, false).unwrap(),
            MigrationReport::default()
        );
    });
}

fn has_column(connection: &mut Conn, table: &str, column: &str) -> bool {
    connection
        .exec_first(
            "SELECT EXISTS (SELECT 1 FROM information_schema.COLUMNS
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ? AND COLUMN_NAME = ?)",
            (table, column),
        )
        .unwrap()
        .unwrap()
}

fn assert_server_error(error: mysql::Error, code: u16) {
    match error {
        mysql::Error::MySqlError(error) => assert_eq!(error.code, code, "{error}"),
        other => panic!("expected MariaDB error {code}, got {other:?}"),
    }
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn applies_shared_sqlite_and_native_mariadb_sources_and_decimal_options() {
    TestDatabase::run(|connection, database| {
        #[cfg(feature = "sqlite")]
        let sqlite = Schema::parse(
            "CREATE TABLE portable_item (id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT NOT NULL UNIQUE, day DATE DEFAULT CURRENT_DATE)",
            Dialect::Sqlite,
        )
        .unwrap();
        let native = Schema::parse(
            "CREATE DATABASE source_namespace; CREATE TABLE source_namespace.native_item (id INT UNSIGNED PRIMARY KEY)",
            Dialect::MariaDb,
        )
        .unwrap();
        let postgres = Schema::parse(
            "CREATE TABLE prices (amount NUMERIC NOT NULL DEFAULT 12.50)",
            Dialect::Postgres,
        )
        .unwrap();
        let options = MigrationOptions {
            mariadb: MariaDbOptions {
                unbounded_numeric: MariaDbUnboundedNumeric::Decimal {
                    precision: 12,
                    scale: 2,
                },
                ..MariaDbOptions::default()
            },
            ..MigrationOptions::default()
        };
        for (schema, table) in [
            #[cfg(feature = "sqlite")]
            (&sqlite, "portable_item"),
            (&native, "native_item"),
            (&postgres, "prices"),
        ] {
            schema
                .validate_for(&[Target::MariaDb { database }], &options)
                .unwrap();
            assert!(
                migrate_schema(connection, schema, &options)
                    .unwrap()
                    .applied_statements
                    > 0
            );
            assert!(has_table(connection, table));
            assert_eq!(
                migrate_schema(connection, schema, &options)
                    .unwrap()
                    .applied_statements,
                0
            );
        }
        #[cfg(feature = "sqlite")]
        {
            connection
                .query_drop("INSERT INTO portable_item (label) VALUES ('first')")
                .unwrap();
            let result: Option<(u64, bool)> = connection
                .query_first("SELECT id, day = CURRENT_DATE FROM portable_item")
                .unwrap();
            assert_eq!(result, Some((1, true)));
        }
        let data_type: Option<String> = connection.query_first(
            "SELECT COLUMN_TYPE FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'prices'",
        ).unwrap();
        assert_eq!(data_type.as_deref(), Some("decimal(12,2)"));
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn translates_postgres_schema_with_generated_ids_defaults_and_cyclic_foreign_keys() {
    TestDatabase::run(|connection, _| {
        let schema = "
            CREATE TABLE public.project (
                id BIGSERIAL PRIMARY KEY,
                code VARCHAR(80) NOT NULL UNIQUE,
                description TEXT NOT NULL UNIQUE,
                lead_task_id BIGINT,
                CONSTRAINT project_lead_task_fk
                    FOREIGN KEY (lead_task_id) REFERENCES public.task (id)
            );
            CREATE TABLE public.task (
                id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
                project_id BIGINT NOT NULL REFERENCES public.project (id) ON DELETE CASCADE,
                active BOOLEAN NOT NULL DEFAULT true,
                created_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
                business_date DATE NOT NULL DEFAULT CURRENT_DATE,
                clock_time TIME NOT NULL DEFAULT LOCALTIME
            );
            CREATE INDEX task_project_idx ON public.task USING btree (project_id);
        ";
        let report = migrate(connection, schema, SourceDialect::Postgres, false).unwrap();
        assert!(report.applied_statements > 0);
        assert!(report.skipped_drops.is_empty());

        connection
            .query_drop(
                "INSERT INTO project (code, description) VALUES ('bridge', REPEAT('x', 4000))",
            )
            .unwrap();
        let project = connection.last_insert_id();
        assert!(project > 0);
        connection
            .exec_drop("INSERT INTO task (project_id) VALUES (?)", (project,))
            .unwrap();
        let task = connection.last_insert_id();
        assert!(task > 0);
        connection
            .exec_drop(
                "UPDATE project SET lead_task_id = ? WHERE id = ?",
                (task, project),
            )
            .unwrap();

        let defaults: Option<(bool, bool, bool, bool)> = connection
            .exec_first(
                "SELECT active, created_at IS NOT NULL, business_date IS NOT NULL,
                        clock_time IS NOT NULL FROM task WHERE id = ?",
                (task,),
            )
            .unwrap();
        assert_eq!(defaults, Some((true, true, true, true)));
        assert_server_error(
            connection
                .query_drop("INSERT INTO project (code, description) VALUES ('bridge', 'other')")
                .unwrap_err(),
            1062,
        );
        assert_server_error(
            connection
                .query_drop(
                    "INSERT INTO project (code, description) VALUES ('tunnel', REPEAT('x', 4000))",
                )
                .unwrap_err(),
            1062,
        );
        assert_server_error(
            connection
                .query_drop("INSERT INTO task (project_id) VALUES (-1)")
                .unwrap_err(),
            1452,
        );
        let index: Option<String> = connection
            .query_first(
                "SELECT INDEX_TYPE FROM information_schema.STATISTICS
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'task'
                 AND INDEX_NAME = 'task_project_idx'",
            )
            .unwrap();
        assert_eq!(index.as_deref(), Some("BTREE"));
        let created_at: Option<(String, u64)> = connection
            .query_first(
                "SELECT DATA_TYPE, DATETIME_PRECISION FROM information_schema.COLUMNS
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'task'
                 AND COLUMN_NAME = 'created_at'",
            )
            .unwrap();
        assert_eq!(created_at, Some(("timestamp".into(), 6)));
        assert_eq!(
            migrate(connection, schema, SourceDialect::Postgres, false).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn applies_native_schema_and_additive_changes_in_place() {
    TestDatabase::run(|connection, _| {
        let original = "
            CREATE TABLE `order` (
                id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
                label VARCHAR(80) NOT NULL,
                quantity INT NOT NULL
            );
        ";
        migrate(connection, original, SourceDialect::MariaDb, false).unwrap();
        connection
            .query_drop(
                "INSERT INTO `order` (label, quantity) VALUES ('Apples', 10), ('Pears', 20)",
            )
            .unwrap();

        let desired = r"
            CREATE TABLE `order` (
                id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY,
                label VARCHAR(80) NOT NULL,
                quantity BIGINT NOT NULL,
                priority INT NOT NULL DEFAULT 7,
                note VARCHAR(80) NOT NULL DEFAULT 'aisle\\owner''s',
                CONSTRAINT order_label_key UNIQUE (label)
            );
            CREATE INDEX order_priority_idx ON `order` (priority);
        ";
        let report = migrate(connection, desired, SourceDialect::MariaDb, false).unwrap();
        assert!(report.applied_statements > 0);
        assert!(report.skipped_drops.is_empty());
        let rows: Vec<(u32, String, i64, i32)> = connection
            .query("SELECT id, label, quantity, priority FROM `order` ORDER BY id")
            .unwrap();
        assert_eq!(
            rows,
            [(1, "Apples".into(), 10, 7), (2, "Pears".into(), 20, 7)]
        );
        let note: Option<String> = connection
            .query_first("SELECT note FROM `order` WHERE id = 1")
            .unwrap();
        assert_eq!(note.as_deref(), Some(r"aisle\owner's"));
        assert_server_error(
            connection
                .query_drop("INSERT INTO `order` (label, quantity) VALUES ('Apples', 30)")
                .unwrap_err(),
            1062,
        );
        assert_eq!(
            migrate(connection, desired, SourceDialect::MariaDb, false).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn reports_disabled_drops_and_requires_explicit_scope_for_table_removal() {
    TestDatabase::run(|connection, database| {
        connection
            .query_drop("CREATE TABLE kept (id INT PRIMARY KEY, old_value INT)")
            .unwrap();
        connection
            .query_drop("CREATE TABLE retired (id INT PRIMARY KEY)")
            .unwrap();
        connection
            .query_drop("INSERT INTO kept VALUES (1, 42)")
            .unwrap();
        let desired = "CREATE TABLE kept (id INTEGER PRIMARY KEY);";
        let report = migrate(connection, desired, SourceDialect::MariaDb, false).unwrap();
        assert_eq!(
            report,
            MigrationReport {
                applied_statements: 0,
                skipped_drops: vec![SkippedDrop::Column {
                    schema: database.into(),
                    table: "kept".into(),
                    column: "old_value".into(),
                }],
            }
        );
        let old_value: Option<i32> = connection
            .query_first("SELECT old_value FROM kept")
            .unwrap();
        assert_eq!(old_value, Some(42));

        let report = migrate(connection, desired, SourceDialect::MariaDb, true).unwrap();
        assert!(report.applied_statements > 0);
        assert!(!has_column(connection, "kept", "old_value"));
        assert!(has_table(connection, "retired"));

        let managed = format!("CREATE DATABASE `{database}`; {desired}");
        let report = migrate(connection, &managed, SourceDialect::MariaDb, false).unwrap();
        assert_eq!(
            report,
            MigrationReport {
                applied_statements: 0,
                skipped_drops: vec![SkippedDrop::Table {
                    schema: database.into(),
                    table: "retired".into(),
                }],
            }
        );
        let managed_postgres = format!("CREATE SCHEMA public; {desired}");
        let report = migrate(connection, &managed_postgres, SourceDialect::Postgres, true).unwrap();
        assert!(report.applied_statements > 0);
        assert!(report.skipped_drops.is_empty());
        assert!(!has_table(connection, "retired"));
        let id: Option<i32> = connection.query_first("SELECT id FROM kept").unwrap();
        assert_eq!(id, Some(1));
        assert_eq!(
            migrate(connection, &managed_postgres, SourceDialect::Postgres, true).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn rejects_dropping_a_parent_column_used_by_an_unmanaged_foreign_key() {
    TestDatabase::run(|connection, _| {
        connection
            .query_drop("CREATE TABLE parent (id INT PRIMARY KEY, legacy INT NOT NULL UNIQUE)")
            .unwrap();
        connection
            .query_drop(
                "CREATE TABLE child (legacy INT NOT NULL,
                 CONSTRAINT child_parent_fk FOREIGN KEY (legacy) REFERENCES parent (legacy))",
            )
            .unwrap();
        connection
            .query_drop("INSERT INTO parent VALUES (1, 42)")
            .unwrap();
        connection
            .query_drop("INSERT INTO child VALUES (42)")
            .unwrap();

        let desired = "
            CREATE TABLE audit_log (id INT PRIMARY KEY);
            CREATE TABLE parent (id INT PRIMARY KEY);
        ";
        let error = migrate(connection, desired, SourceDialect::MariaDb, true).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported(ref message) if message.contains("child_parent_fk")),
            "{error:?}"
        );
        assert!(!has_table(connection, "audit_log"));
        let retained: Option<i32> = connection
            .query_first("SELECT parent.legacy FROM parent JOIN child USING (legacy)")
            .unwrap();
        assert_eq!(retained, Some(42));
        assert_server_error(
            connection
                .query_drop("INSERT INTO child VALUES (0)")
                .unwrap_err(),
            1452,
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn replaces_a_foreign_key_action_using_a_new_constraint_name() {
    TestDatabase::run(|connection, _| {
        let schema = |constraint, on_delete| {
            format!(
                "CREATE TABLE parent (id INT PRIMARY KEY);
                 CREATE TABLE child (
                     id INT PRIMARY KEY,
                     parent_id INT NOT NULL,
                     CONSTRAINT {constraint} FOREIGN KEY (parent_id) REFERENCES parent (id)
                         ON DELETE {on_delete}
                 );"
            )
        };
        let original = schema("child_parent_fk", "RESTRICT");
        migrate(connection, &original, SourceDialect::MariaDb, false).unwrap();
        connection
            .query_drop("INSERT INTO parent VALUES (1)")
            .unwrap();
        connection
            .query_drop("INSERT INTO child VALUES (2, 1)")
            .unwrap();

        let same_name = schema("child_parent_fk", "CASCADE");
        let desired = format!("CREATE TABLE audit_log (id INT PRIMARY KEY); {same_name}");
        let error = migrate(connection, &desired, SourceDialect::MariaDb, false).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported(ref message) if message.contains("child_parent_fk")),
            "{error:?}"
        );
        assert!(!has_table(connection, "audit_log"));
        assert_server_error(
            connection
                .query_drop("DELETE FROM parent WHERE id = 1")
                .unwrap_err(),
            1451,
        );

        let renamed = schema("child_parent_cascade_fk", "CASCADE");
        let report = migrate(connection, &renamed, SourceDialect::MariaDb, false).unwrap();
        assert_eq!(report.applied_statements, 1);
        connection
            .query_drop("DELETE FROM parent WHERE id = 1")
            .unwrap();
        let child_rows: Option<u64> = connection
            .query_first("SELECT COUNT(*) FROM child")
            .unwrap();
        assert_eq!(child_rows, Some(0));
        assert_eq!(
            migrate(connection, &renamed, SourceDialect::MariaDb, false).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn leaves_an_existing_caller_transaction_open() {
    TestDatabase::run(|connection, _| {
        connection
            .query_drop("CREATE TABLE records (id INT)")
            .unwrap();
        connection.query_drop("START TRANSACTION").unwrap();
        connection
            .query_drop("INSERT INTO records VALUES (1)")
            .unwrap();

        let desired = "CREATE TABLE records (id INT, label VARCHAR(80));";
        assert!(matches!(
            migrate(connection, desired, SourceDialect::MariaDb, false),
            Err(Error::MariaDbActiveTransaction)
        ));
        let in_transaction: Option<bool> =
            connection.query_first("SELECT @@in_transaction").unwrap();
        assert_eq!(in_transaction, Some(true));
        connection.query_drop("ROLLBACK").unwrap();
        let count: Option<u64> = connection
            .query_first("SELECT COUNT(*) FROM records")
            .unwrap();
        assert_eq!(count, Some(0));
        assert!(!has_column(connection, "records", "label"));
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn rejects_a_temporary_table_that_shadows_a_persistent_target() {
    TestDatabase::run(|connection, _| {
        connection
            .query_drop("CREATE TABLE records (id INT)")
            .unwrap();
        connection
            .query_drop("INSERT INTO records VALUES (1)")
            .unwrap();
        connection
            .query_drop("CREATE TEMPORARY TABLE records (id INT)")
            .unwrap();
        connection
            .query_drop("INSERT INTO records VALUES (2)")
            .unwrap();

        let desired = "CREATE TABLE records (id INT, label VARCHAR(80));";
        let error = migrate(connection, desired, SourceDialect::MariaDb, false).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported(ref message) if message.contains("temporary table")),
            "{error:?}"
        );
        let temporary: Option<i32> = connection.query_first("SELECT id FROM records").unwrap();
        assert_eq!(temporary, Some(2));
        assert_server_error(
            connection
                .query_drop("SELECT label FROM records")
                .unwrap_err(),
            1054,
        );
        connection
            .query_drop("DROP TEMPORARY TABLE records")
            .unwrap();
        let persistent: Option<i32> = connection.query_first("SELECT id FROM records").unwrap();
        assert_eq!(persistent, Some(1));
        assert!(!has_column(connection, "records", "label"));
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn reports_persistent_ddl_after_a_later_statement_fails() {
    TestDatabase::run(|connection, database| {
        connection
            .query_drop("CREATE TABLE items (id INT PRIMARY KEY, label VARCHAR(80) NOT NULL)")
            .unwrap();
        connection
            .query_drop("INSERT INTO items VALUES (1, 'same'), (2, 'same')")
            .unwrap();
        connection
            .query_drop("SET SESSION sql_mode = 'ANSI_QUOTES'")
            .unwrap();
        let desired = "
            CREATE TABLE audit_log (id INT PRIMARY KEY);
            CREATE TABLE items (
                id INT PRIMARY KEY,
                label VARCHAR(80) NOT NULL,
                CONSTRAINT items_label_key UNIQUE (label)
            );
        ";
        let error = migrate(connection, desired, SourceDialect::MariaDb, false).unwrap_err();
        let Error::MariaDbPartialMigration {
            applied_statements,
            source,
        } = error
        else {
            panic!("expected a partial MariaDB migration, got {error:?}");
        };
        assert_eq!(applied_statements, 1);
        let Error::MariaDbDatabase { source, .. } = *source else {
            panic!("expected a MariaDB database error, got {source:?}");
        };
        assert_server_error(source, 1062);
        let sql_mode: Option<String> = connection.query_first("SELECT @@session.sql_mode").unwrap();
        assert_eq!(sql_mode.as_deref(), Some("ANSI_QUOTES"));

        let mut retry = TestDatabase::connect();
        retry.select_db(database).unwrap();
        assert!(has_table(&mut retry, "audit_log"));
        let count: Option<u64> = retry.query_first("SELECT COUNT(*) FROM items").unwrap();
        assert_eq!(count, Some(2));

        retry.query_drop("DELETE FROM items WHERE id = 2").unwrap();
        let report = migrate(&mut retry, desired, SourceDialect::MariaDb, false).unwrap();
        assert_eq!(report.applied_statements, 1);
        assert_eq!(
            migrate(&mut retry, desired, SourceDialect::MariaDb, false).unwrap(),
            MigrationReport::default()
        );
    });
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_MARIADB_URL"]
fn rejects_dml_before_executing_schema_changes() {
    TestDatabase::run(|connection, _| {
        let desired = "CREATE TABLE items (id INT PRIMARY KEY); INSERT INTO items VALUES (1);";
        for dialect in [SourceDialect::MariaDb, SourceDialect::Postgres] {
            let result = migrate(connection, desired, dialect, false);
            assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
            assert!(!has_table(connection, "items"));
        }
    });
}
