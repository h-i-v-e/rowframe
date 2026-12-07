#![cfg(feature = "postgres")]

use std::env;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use postgres::error::SqlState;
use postgres::{Client, NoTls};
use schema_conform::postgres::{
    PostgresMigrationOperationKind::{DropsObject, MayScanOrRewrite, Ordinary},
    migrate, migrate_schema, plan, plan_schema,
};
use schema_conform::{Error, MigrationOptions, MigrationReport, Schema};

static NEXT_SCHEMA: AtomicU64 = AtomicU64::new(0);

struct TestDatabase {
    client: Client,
    schema: String,
    dependencies: String,
}

impl TestDatabase {
    fn connect() -> Self {
        let url = env::var("SCHEMA_CONFORM_TEST_DATABASE_URL")
            .expect("set SCHEMA_CONFORM_TEST_DATABASE_URL to a disposable PostgreSQL database");
        let client = Client::connect(&url, NoTls).expect("connect to the PostgreSQL test database");
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let id = NEXT_SCHEMA.fetch_add(1, Ordering::Relaxed);
        let schema = format!(
            "sc_native_{:x}_{id:x}_{:x}",
            std::process::id(),
            timestamp.as_nanos()
        );
        let dependencies = format!("{schema}_deps");
        Self {
            client,
            schema,
            dependencies,
        }
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        if let Err(error) = self.client.batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {}, {} CASCADE",
            self.schema, self.dependencies
        )) {
            eprintln!("could not clean up PostgreSQL test schemas: {error}");
        }
    }
}

fn read_only<T>(client: &mut Client, action: impl FnOnce(&mut Client) -> T) -> T {
    client
        .batch_execute("SET default_transaction_read_only = on")
        .unwrap();
    let result = action(client);
    client
        .batch_execute("SET default_transaction_read_only = off")
        .unwrap();
    result
}

fn assert_sqlstate(client: &mut Client, sql: &str, expected: &SqlState) {
    let error = client.batch_execute(sql).unwrap_err();
    assert_eq!(error.code(), Some(expected), "{error:?}");
}

fn assert_idempotent(client: &mut Client, sql: &str) {
    assert_eq!(plan(client, sql, false).unwrap(), Default::default());
    assert_eq!(
        migrate(client, sql, false).unwrap(),
        MigrationReport::default()
    );
}

fn enum_labels(client: &mut Client, schema: &str) -> Vec<String> {
    client
        .query(
            "SELECT e.enumlabel::text FROM pg_catalog.pg_enum e
             JOIN pg_catalog.pg_type t ON t.oid = e.enumtypid
             JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
             WHERE n.nspname = $1 AND t.typname = 'job_state' ORDER BY e.enumsortorder",
            &[&schema],
        )
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect()
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn creates_enums_before_dependent_tables_and_adds_labels_in_declaration_order() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let original = format!(
        "CREATE SCHEMA {schema};
         CREATE TYPE {schema}.job_state AS ENUM ('queued', 'finished');
         CREATE TABLE {schema}.jobs (
             id integer PRIMARY KEY,
             state {schema}.job_state NOT NULL DEFAULT 'queued'
         );"
    );
    let preview = read_only(client, |client| plan(client, &original, false)).unwrap();
    assert!(preview.is_complete());
    assert!(enum_labels(client, schema).is_empty());
    let create_enum = preview
        .operations
        .iter()
        .position(|op| op.sql.starts_with("CREATE TYPE "));
    let create_table = preview
        .operations
        .iter()
        .position(|op| op.sql.starts_with("CREATE TABLE "));
    assert!(
        matches!((create_enum, create_table), (Some(enum_pos), Some(table_pos)) if enum_pos < table_pos)
    );
    assert_eq!(
        migrate(client, &original, false)
            .unwrap()
            .applied_statements,
        preview.operations.len()
    );
    assert_idempotent(client, &original);
    client
        .batch_execute(&format!("INSERT INTO {schema}.jobs (id) VALUES (1)"))
        .unwrap();

    let desired = original.replace(
        "'queued', 'finished'",
        "'new', 'queued', 'owner''s review', 'running', 'finished', 'archived'",
    );
    let preview = read_only(client, |client| plan(client, &desired, false)).unwrap();
    assert!(preview.is_complete());
    assert_eq!(preview.operations.len(), 4);
    assert!(preview.operations.iter().all(|op| {
        op.sql.starts_with("ALTER TYPE ") && op.sql.contains(" ADD VALUE ") && op.kind == Ordinary
    }));
    assert_eq!(enum_labels(client, schema), ["queued", "finished"]);
    assert_eq!(
        migrate(client, &desired, false).unwrap().applied_statements,
        preview.operations.len()
    );
    assert_eq!(
        enum_labels(client, schema),
        [
            "new",
            "queued",
            "owner's review",
            "running",
            "finished",
            "archived"
        ]
    );
    client
        .batch_execute(&format!(
            "INSERT INTO {schema}.jobs VALUES (2, 'owner''s review')"
        ))
        .unwrap();
    let state = client
        .query_one(
            &format!("SELECT state::text FROM {schema}.jobs WHERE id = 1"),
            &[],
        )
        .unwrap();
    assert_eq!(state.get::<_, &str>(0), "queued");
    assert_idempotent(client, &desired);
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn rejects_enum_removal_reordering_and_same_step_use_of_a_new_default() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let initial = format!(
        "CREATE SCHEMA {schema};
         CREATE TYPE {schema}.job_state AS ENUM ('queued', 'running', 'finished');
         CREATE TABLE {schema}.jobs (state {schema}.job_state DEFAULT 'queued');"
    );
    migrate(client, &initial, false).unwrap();
    for labels in ["'queued', 'finished'", "'finished', 'running', 'queued'"] {
        let desired = initial.replace("'queued', 'running', 'finished'", labels);
        assert!(matches!(
            plan(client, &desired, true),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            migrate(client, &desired, true),
            Err(Error::Unsupported(_))
        ));
        assert_eq!(
            enum_labels(client, schema),
            ["queued", "running", "finished"]
        );
        assert_idempotent(client, &initial);
    }

    let expanded = initial.replace("'running', 'finished'", "'running', 'finished', 'archived'");
    let with_new_default = expanded.replace("DEFAULT 'queued'", "DEFAULT 'archived'");
    assert!(matches!(
        plan(client, &with_new_default, false),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        migrate(client, &with_new_default, false),
        Err(Error::Unsupported(_))
    ));
    assert_eq!(
        enum_labels(client, schema),
        ["queued", "running", "finished"]
    );
    migrate(client, &expanded, false).unwrap();
    migrate(client, &with_new_default, false).unwrap();
    let state = client
        .query_one(
            &format!("INSERT INTO {schema}.jobs DEFAULT VALUES RETURNING state::text"),
            &[],
        )
        .unwrap();
    assert_eq!(state.get::<_, &str>(0), "archived");
    assert_idempotent(client, &with_new_default);
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn stages_only_new_labels_used_as_enum_array_default_elements() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let original = format!(
        "CREATE SCHEMA {schema};
         CREATE TYPE {schema}.job_state AS ENUM ('prearchived');
         CREATE TABLE {schema}.jobs (history {schema}.job_state[] DEFAULT '{{prearchived}}');"
    );
    migrate(client, &original, false).unwrap();
    let expanded = original.replace("('prearchived')", "('prearchived', 'archived', '')");
    assert_eq!(plan(client, &expanded, false).unwrap().operations.len(), 2);
    migrate(client, &expanded, false).unwrap();
    assert_idempotent(client, &expanded);

    let with_completed = expanded.replace("'archived', ''", "'archived', '', 'completed'");
    let with_new_default = with_completed.replace(
        "'{prearchived}'",
        &format!("ARRAY['completed'::{schema}.job_state]"),
    );
    assert!(matches!(
        plan(client, &with_new_default, false),
        Err(Error::Unsupported(reason)) if reason.contains("completed")
    ));
    assert!(matches!(
        migrate(client, &with_new_default, false),
        Err(Error::Unsupported(reason)) if reason.contains("completed")
    ));
    assert_idempotent(client, &expanded);
    migrate(client, &with_completed, false).unwrap();
    migrate(client, &with_new_default, false).unwrap();
    let row = client
        .query_one(
            &format!("INSERT INTO {schema}.jobs DEFAULT VALUES RETURNING history[1]::text"),
            &[],
        )
        .unwrap();
    assert_eq!(row.get::<_, &str>(0), "completed");
    assert_idempotent(client, &with_new_default);
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn requires_committing_an_enum_label_before_adding_checks_and_index_predicates_that_use_it() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let initial = format!(
        "CREATE SCHEMA {schema};
         CREATE TYPE {schema}.job_state AS ENUM ('queued', 'running');
         CREATE TABLE {schema}.jobs (id integer, state {schema}.job_state);"
    );
    migrate(client, &initial, false).unwrap();
    let expanded = initial.replace("'running'", "'running', 'archived'");
    let check = expanded.replace(
        &format!("state {schema}.job_state);"),
        &format!(
            "state {schema}.job_state, CONSTRAINT archive_id CHECK (state <> 'archived' OR id > 0));"
        ),
    );
    let index =
        format!("CREATE INDEX jobs_archived ON {schema}.jobs (id) WHERE state = 'archived';");
    let partial = format!("{expanded}\n{index}");
    for desired in [&check, &partial] {
        assert!(matches!(
            read_only(client, |client| plan(client, desired, false)),
            Err(Error::Unsupported(reason)) if reason.contains("archived")
        ));
        assert!(matches!(
            migrate(client, desired, false),
            Err(Error::Unsupported(reason)) if reason.contains("archived")
        ));
        assert_eq!(enum_labels(client, schema), ["queued", "running"]);
        assert_idempotent(client, &initial);
    }
    migrate(client, &expanded, false).unwrap();
    let desired = format!("{check}\n{index}");
    let preview = plan(client, &desired, false).unwrap();
    assert_eq!(preview.operations.len(), 2);
    assert_eq!(
        migrate(client, &desired, false).unwrap().applied_statements,
        preview.operations.len()
    );
    client
        .batch_execute(&format!("INSERT INTO {schema}.jobs VALUES (1, 'archived')"))
        .unwrap();
    assert_sqlstate(
        client,
        &format!("INSERT INTO {schema}.jobs VALUES (0, 'archived')"),
        &SqlState::CHECK_VIOLATION,
    );
    assert_idempotent(client, &desired);
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn recognizes_only_explicit_existing_external_types_and_keeps_their_constraints() {
    let mut database = TestDatabase::connect();
    let (client, schema, dependencies) = (
        &mut database.client,
        &database.schema,
        &database.dependencies,
    );
    let type_name = format!("{dependencies}.positive_quantity");
    let sql = format!(
        "CREATE SCHEMA {schema};
         CREATE TABLE {schema}.items (quantity {type_name} NOT NULL);"
    );
    let parsed = Schema::parse_postgres_with_external_types(&sql, &[&type_name]).unwrap();
    let options = MigrationOptions::default();
    assert!(matches!(
        plan_schema(client, &parsed, &options),
        Err(Error::Unsupported(reason)) if reason.contains(&type_name)
    ));
    assert!(matches!(
        migrate_schema(client, &parsed, &options),
        Err(Error::Unsupported(reason)) if reason.contains(&type_name)
    ));
    let namespace_exists = client
        .query_one("SELECT to_regnamespace($1) IS NOT NULL", &[&schema])
        .unwrap()
        .get::<_, bool>(0);
    assert!(!namespace_exists);

    client
        .batch_execute(&format!(
            "CREATE SCHEMA {dependencies}; CREATE DOMAIN {type_name} AS integer CHECK (VALUE > 0)"
        ))
        .unwrap();
    assert!(matches!(
        plan(client, &sql, false),
        Err(Error::Unsupported(_))
    ));
    let preview = read_only(client, |client| plan_schema(client, &parsed, &options)).unwrap();
    assert!(preview.is_complete());
    assert!(
        preview
            .operations
            .iter()
            .all(|op| !op.sql.contains("CREATE TYPE "))
    );
    assert_eq!(
        migrate_schema(client, &parsed, &options)
            .unwrap()
            .applied_statements,
        preview.operations.len()
    );
    client
        .batch_execute(&format!("INSERT INTO {schema}.items VALUES (1)"))
        .unwrap();
    assert_sqlstate(
        client,
        &format!("INSERT INTO {schema}.items VALUES (0)"),
        &SqlState::CHECK_VIOLATION,
    );
    assert_eq!(
        plan_schema(client, &parsed, &options).unwrap(),
        Default::default()
    );
    assert_eq!(
        migrate_schema(client, &parsed, &options).unwrap(),
        MigrationReport::default()
    );
    let conflicting_enum = format!("CREATE TYPE {type_name} AS ENUM ('small')");
    assert!(matches!(
        migrate(client, &conflicting_enum, true),
        Err(Error::Unsupported(reason)) if reason.contains("live non-enum type")
    ));
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL and a server with PostGIS available"]
fn preserves_external_postgis_type_modifiers() {
    let mut database = TestDatabase::connect();
    let (client, schema, dependencies) = (
        &mut database.client,
        &database.schema,
        &database.dependencies,
    );
    let existing = client
        .query_opt(
            "SELECT n.nspname::text FROM pg_catalog.pg_extension e
         JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
         WHERE e.extname = 'postgis'",
            &[],
        )
        .unwrap();
    let extension_schema = if let Some(row) = existing {
        row.get::<_, String>(0)
    } else {
        let available: bool = client.query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_available_extensions WHERE name = 'postgis')", &[]
        ).unwrap().get(0);
        if !available {
            eprintln!("PostGIS is unavailable on this PostgreSQL server");
            return;
        }
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {dependencies}; CREATE EXTENSION postgis WITH SCHEMA {dependencies}"
            ))
            .unwrap();
        dependencies.to_owned()
    };
    let extension_schema = extension_schema.replace('"', "\"\"");
    let geometry = format!("\"{extension_schema}\".geometry");
    let geography = format!("\"{extension_schema}\".geography");
    let external = [geometry.as_str(), geography.as_str()];
    let sql = format!(
        "CREATE SCHEMA {schema};
         CREATE TABLE {schema}.places (
             location {geometry}(Point, 4326),
             coordinates {geography}(Point, 4326)
         );"
    );
    let parsed = Schema::parse_postgres_with_external_types(&sql, &external).unwrap();
    let options = MigrationOptions::default();
    let preview = read_only(client, |client| plan_schema(client, &parsed, &options)).unwrap();
    assert!(preview.is_complete());
    assert!(preview.operations.iter().any(|op| op.sql.contains("4326")));
    assert_eq!(
        migrate_schema(client, &parsed, &options)
            .unwrap()
            .applied_statements,
        preview.operations.len()
    );
    let relation = format!("{schema}.places");
    let typmod = client.query_one(
        &format!("SELECT \"{extension_schema}\".postgis_typmod_type(atttypmod),
                         \"{extension_schema}\".postgis_typmod_srid(atttypmod)
                  FROM pg_catalog.pg_attribute WHERE attrelid = to_regclass($1) AND attname = 'location'"),
        &[&relation]
    ).unwrap();
    assert_eq!(typmod.get::<_, &str>(0), "Point");
    assert_eq!(typmod.get::<_, i32>(1), 4326);

    let equivalent_sql = sql.replace(
        &format!("{geography}(Point, 4326)"),
        &format!("{geography}(Point)"),
    );
    let equivalent =
        Schema::parse_postgres_with_external_types(&equivalent_sql, &external).unwrap();
    for schema in [&parsed, &equivalent] {
        assert_eq!(
            read_only(client, |client| plan_schema(client, schema, &options)).unwrap(),
            Default::default()
        );
        assert_eq!(
            migrate_schema(client, schema, &options).unwrap(),
            MigrationReport::default()
        );
    }
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn reconciles_named_and_unnamed_checks_and_rolls_back_a_failing_validation() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let original = format!(
        "CREATE SCHEMA {schema};
         CREATE TABLE {schema}.items (
             status varchar(16),
             quantity integer CHECK (quantity BETWEEN 0 AND 99),
             CONSTRAINT item_status CHECK (status IN ('draft', 'paid'))
         );"
    );
    migrate(client, &original, false).unwrap();
    assert_idempotent(client, &original);
    client
        .batch_execute(&format!("INSERT INTO {schema}.items VALUES ('paid', 50)"))
        .unwrap();
    assert_sqlstate(
        client,
        &format!("INSERT INTO {schema}.items VALUES ('draft', 100)"),
        &SqlState::CHECK_VIOLATION,
    );
    assert_sqlstate(
        client,
        &format!("INSERT INTO {schema}.items VALUES ('final', 20)"),
        &SqlState::CHECK_VIOLATION,
    );

    let desired = original.replace("'draft', 'paid'", "'draft', 'paid', 'final'");
    let preview = read_only(client, |client| plan(client, &desired, false)).unwrap();
    assert!(preview.is_complete());
    assert_eq!(preview.operations.len(), 2);
    assert_eq!(preview.operations[0].kind, DropsObject);
    assert_eq!(preview.operations[1].kind, MayScanOrRewrite);
    assert!(
        preview
            .operations
            .iter()
            .all(|op| op.sql.contains("\"item_status\""))
    );
    assert_eq!(
        migrate(client, &desired, false).unwrap().applied_statements,
        preview.operations.len()
    );
    client
        .batch_execute(&format!("INSERT INTO {schema}.items VALUES ('final', 20)"))
        .unwrap();
    assert_idempotent(client, &desired);

    let invalid = desired.replace("'draft', 'paid', 'final'", "'draft', 'final'");
    let invalid_preview = plan(client, &invalid, false).unwrap();
    assert_eq!(invalid_preview.operations.len(), 2);
    let error = migrate(client, &invalid, false).unwrap_err();
    assert!(
        matches!(error, Error::Database { source, .. } if source.code() == Some(&SqlState::CHECK_VIOLATION))
    );
    assert_idempotent(client, &desired);
    assert_sqlstate(
        client,
        &format!("INSERT INTO {schema}.items VALUES ('unexpected', 20)"),
        &SqlState::CHECK_VIOLATION,
    );
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn defers_check_validation_and_upgrades_the_same_constraint() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let table = format!("{schema}.items");
    let original = format!("CREATE SCHEMA {schema}; CREATE TABLE {table} (quantity integer);");
    let deferred = format!(
        "{original} ALTER TABLE ONLY {table} ADD CONSTRAINT \"Positive Quantity\" \
         CHECK (quantity > 0) NOT VALID;"
    );
    let validated = format!(
        "CREATE SCHEMA {schema}; CREATE TABLE {table} (quantity integer, \
         CONSTRAINT \"Positive Quantity\" CHECK (quantity > 0));"
    );
    migrate(client, &original, false).unwrap();
    client
        .batch_execute(&format!("INSERT INTO {table} VALUES (-1)"))
        .unwrap();

    let check_state = |client: &mut Client| {
        let row = client
            .query_one(
                "SELECT oid::bigint, convalidated FROM pg_catalog.pg_constraint \
                 WHERE conrelid = to_regclass($1) AND conname = 'Positive Quantity'",
                &[&table],
            )
            .unwrap();
        (row.get::<_, i64>(0), row.get::<_, bool>(1))
    };
    let preview = read_only(client, |client| plan(client, &deferred, false)).unwrap();
    assert!(preview.is_complete());
    let [addition] = preview.operations.as_slice() else {
        panic!("expected a single CHECK addition");
    };
    assert_eq!(addition.kind, Ordinary);
    assert!(addition.sql.ends_with("NOT VALID"));
    assert_eq!(
        migrate(client, &deferred, false)
            .unwrap()
            .applied_statements,
        1
    );
    let (oid, is_validated) = check_state(client);
    assert!(!is_validated);
    assert_idempotent(client, &deferred);

    assert_sqlstate(
        client,
        &format!("INSERT INTO {table} VALUES (-2)"),
        &SqlState::CHECK_VIOLATION,
    );
    assert_sqlstate(
        client,
        &format!("UPDATE {table} SET quantity = -2"),
        &SqlState::CHECK_VIOLATION,
    );
    let preview = read_only(client, |client| plan(client, &validated, false)).unwrap();
    assert!(preview.is_complete());
    let [validation] = preview.operations.as_slice() else {
        panic!("expected in-place CHECK validation");
    };
    assert_eq!(validation.kind, MayScanOrRewrite);
    assert!(
        validation
            .sql
            .ends_with("VALIDATE CONSTRAINT \"Positive Quantity\"")
    );
    let error = migrate(client, &validated, false).unwrap_err();
    assert!(
        matches!(error, Error::Database { source, .. } if source.code() == Some(&SqlState::CHECK_VIOLATION))
    );
    assert_eq!(check_state(client), (oid, false));
    assert_idempotent(client, &deferred);

    assert_eq!(
        client
            .execute(
                &format!("UPDATE {table} SET quantity = 1 WHERE quantity = -1"),
                &[]
            )
            .unwrap(),
        1
    );
    assert_eq!(
        migrate(client, &validated, false)
            .unwrap()
            .applied_statements,
        1
    );
    assert_eq!(check_state(client), (oid, true));
    assert_idempotent(client, &validated);
    assert_idempotent(client, &deferred);
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn distinguishes_check_constants_with_different_float_precision() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let original = format!(
        "CREATE SCHEMA {schema};
         CREATE TABLE {schema}.readings (
             value double precision,
             CONSTRAINT reading_value CHECK (value = 0.1::real)
         );"
    );
    migrate(client, &original, false).unwrap();
    assert_idempotent(client, &original);
    let insert = format!("INSERT INTO {schema}.readings VALUES (0.1::double precision)");
    assert_sqlstate(client, &insert, &SqlState::CHECK_VIOLATION);

    let desired = original.replace("0.1::real", "0.1::double precision");
    let preview = read_only(client, |client| plan(client, &desired, false)).unwrap();
    assert_eq!(preview.operations.len(), 2);
    assert_eq!(
        migrate(client, &desired, false).unwrap().applied_statements,
        preview.operations.len()
    );
    client.batch_execute(&insert).unwrap();
    assert_idempotent(client, &desired);
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn reconciles_partial_and_expression_btree_indexes_and_enforces_uniqueness() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let original = format!(
        "CREATE SCHEMA {schema};
         CREATE TABLE {schema}.items (tenant integer, slug text, address varchar(80), active boolean, archived boolean);
         CREATE UNIQUE INDEX items_active_slug ON {schema}.items (tenant, slug) WHERE active;
         CREATE UNIQUE INDEX items_address ON {schema}.items (upper(address) DESC);"
    );
    let preview = read_only(client, |client| plan(client, &original, false)).unwrap();
    assert!(preview.is_complete());
    assert_eq!(
        migrate(client, &original, false)
            .unwrap()
            .applied_statements,
        preview.operations.len()
    );
    assert_idempotent(client, &original);
    client
        .batch_execute(&format!(
            "INSERT INTO {schema}.items VALUES (1, 'slug', 'Alice@example.com', true, false),
                                          (1, 'slug', 'bob@example.com', false, false)"
        ))
        .unwrap();
    assert_sqlstate(
        client,
        &format!("INSERT INTO {schema}.items VALUES (1, 'slug', 'new@example.com', true, true)"),
        &SqlState::UNIQUE_VIOLATION,
    );
    assert_sqlstate(
        client,
        &format!(
            "INSERT INTO {schema}.items VALUES (2, 'slug', 'alice@example.com', false, false)"
        ),
        &SqlState::UNIQUE_VIOLATION,
    );

    let desired = original
        .replace("WHERE active", "WHERE active AND archived IS NOT TRUE")
        .replace("upper(address) DESC", "upper(address) DESC, tenant");
    let preview = read_only(client, |client| plan(client, &desired, false)).unwrap();
    assert!(preview.is_complete());
    assert_eq!(
        preview
            .operations
            .iter()
            .filter(|op| op.kind == DropsObject)
            .count(),
        2
    );
    assert_eq!(
        preview
            .operations
            .iter()
            .filter(|op| op.kind == MayScanOrRewrite)
            .count(),
        2
    );
    assert_eq!(preview.operations.len(), 4);
    assert_eq!(
        migrate(client, &desired, false).unwrap().applied_statements,
        preview.operations.len()
    );
    client
        .batch_execute(&format!(
            "INSERT INTO {schema}.items VALUES (1, 'slug', 'new@example.com', true, true),
                                          (2, 'slug', 'alice@example.com', false, false)"
        ))
        .unwrap();
    assert_sqlstate(
        client,
        &format!("INSERT INTO {schema}.items VALUES (1, 'slug', 'fresh@example.com', true, NULL)"),
        &SqlState::UNIQUE_VIOLATION,
    );
    assert_sqlstate(
        client,
        &format!(
            "INSERT INTO {schema}.items VALUES (2, 'other', 'ALICE@example.com', false, false)"
        ),
        &SqlState::UNIQUE_VIOLATION,
    );
    assert_idempotent(client, &desired);
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn retains_guards_for_unsupported_live_checks_and_indexes() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    client
        .batch_execute(&format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.checked (quantity integer);
             ALTER TABLE {schema}.checked ADD CONSTRAINT unchecked CHECK (quantity > 0) NO INHERIT;
             CREATE TABLE {schema}.indexed (quantity integer);
             CREATE INDEX hash_quantity ON {schema}.indexed USING hash (quantity);
             CREATE TABLE {schema}.expressions (quantity integer);
             CREATE INDEX expression_pattern ON {schema}.expressions
                 (lower(quantity::text) text_pattern_ops) WHERE quantity > 0;"
        ))
        .unwrap();
    for (table, object) in [
        ("checked", "unchecked"),
        ("indexed", "hash_quantity"),
        ("expressions", "expression_pattern"),
    ] {
        let desired = format!("CREATE TABLE {schema}.{table} (quantity integer, extra text);");
        assert!(matches!(
            plan(client, &desired, true),
            Err(Error::Unsupported(reason)) if reason.contains(object)
        ));
        assert!(matches!(
            migrate(client, &desired, true),
            Err(Error::Unsupported(reason)) if reason.contains(object)
        ));
        let added: bool = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute
             WHERE attrelid = to_regclass($1) AND attname = 'extra')",
                &[&format!("{schema}.{table}")],
            )
            .unwrap()
            .get(0);
        assert!(!added);
    }
}

#[test]
#[cfg(feature = "query-analysis")]
fn partial_and_expression_unique_indexes_do_not_prove_column_equality_is_unique() {
    use schema_conform::{Dialect, RowBound, postgres::describe_query};

    for (index, row_bound) in [
        ("(address) WHERE active", RowBound::Unknown),
        ("(lower(address))", RowBound::Unknown),
        ("(address)", RowBound::AtMostOne),
    ] {
        let desired = format!(
            "CREATE TABLE accounts (address text, active boolean);
             CREATE UNIQUE INDEX accounts_address ON accounts {index};"
        );
        let schema = Schema::parse(&desired, Dialect::Postgres).unwrap();
        let description = describe_query(
            &schema,
            "SELECT address FROM accounts WHERE address = $1",
            &Default::default(),
        )
        .unwrap();
        assert_eq!(description.row_bound, row_bound, "{index}");
    }
}

#[test]
#[cfg(any(feature = "sqlite", feature = "mariadb"))]
fn rejects_portable_projection_of_each_native_check_and_advanced_index() {
    use schema_conform::{Dialect, Target};

    let options = MigrationOptions::default();
    for desired in [
        "CREATE TABLE items (address text, active boolean, CHECK (address <> ''))",
        "CREATE TABLE items (address text, active boolean);
         CREATE INDEX items_address ON items (address) WHERE active",
        "CREATE TABLE items (address text, active boolean);
         CREATE INDEX items_address ON items (lower(address))",
    ] {
        let schema = Schema::parse(desired, Dialect::Postgres).unwrap();
        schema.validate_for(&[Target::Postgres], &options).unwrap();
        let targets = [
            #[cfg(feature = "sqlite")]
            Target::Sqlite,
            #[cfg(feature = "mariadb")]
            Target::MariaDb { database: "app" },
        ];
        for target in targets {
            assert!(
                matches!(
                    schema.validate_for(&[target], &options),
                    Err(Error::TargetValidation { source, .. })
                        if matches!(*source, Error::Unsupported(_))
                ),
                "expected portability validation to reject {desired:?} for {target:?}"
            );
        }
    }
}

#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn reconciles_native_defaults_and_compares_catalog_forms_read_only() {
    let mut database = TestDatabase::connect();
    let (client, schema) = (&mut database.client, &database.schema);
    let desired = format!(
        "CREATE SCHEMA {schema};
         CREATE TABLE {schema}.settings (
             shift_start time(2) DEFAULT TIME '04:05:06.445',
             extras jsonb DEFAULT '[   ]'::jsonb,
             expires_at bigint DEFAULT CAST(EXTRACT(EPOCH FROM CURRENT_TIMESTAMP) AS bigint)
         );"
    );
    migrate(client, &desired, false).unwrap();
    let equivalent = format!(
        "CREATE SCHEMA {schema};
         CREATE TABLE {schema}.settings (
             shift_start time(2) DEFAULT '04:05:06.45'::time without time zone,
             extras jsonb DEFAULT '[]',
             expires_at bigint DEFAULT (EXTRACT(epoch FROM pg_catalog.now()))::int8
         );"
    );
    assert_eq!(
        read_only(client, |client| plan(client, &equivalent, false)).unwrap(),
        Default::default()
    );

    let output = client
        .query_one(
            &format!(
                "INSERT INTO {schema}.settings DEFAULT VALUES
                 RETURNING shift_start::text, extras::text,
                     expires_at = EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::bigint"
            ),
            &[],
        )
        .unwrap();
    assert_eq!(output.get::<_, &str>(0), "04:05:06.45");
    assert_eq!(output.get::<_, &str>(1), "[]");
    assert!(output.get::<_, bool>(2));

    let changed = equivalent.replace("'04:05:06.45'", "'04:05:06.46'");
    let preview = read_only(client, |client| plan(client, &changed, false)).unwrap();
    assert_eq!(preview.operations.len(), 1);
    assert!(preview.operations[0].sql.contains("SET DEFAULT"));
    migrate(client, &changed, false).unwrap();
    assert_idempotent(client, &changed);

    client
        .batch_execute(&format!(
            "ALTER TABLE {schema}.settings ALTER COLUMN expires_at
             SET DEFAULT EXTRACT(EPOCH FROM clock_timestamp())::bigint"
        ))
        .unwrap();
    assert!(matches!(
        read_only(client, |client| plan(client, &changed, false)),
        Err(Error::Unsupported(reason)) if reason.contains("expires_at")
    ));
    assert!(matches!(
        migrate(client, &changed, false),
        Err(Error::Unsupported(reason)) if reason.contains("expires_at")
    ));
}

#[test]
#[cfg(any(feature = "sqlite", feature = "mariadb"))]
fn rejects_portable_projection_of_each_native_default() {
    use schema_conform::{Dialect, Target};

    let options = MigrationOptions::default();
    let targets = [
        #[cfg(feature = "sqlite")]
        Target::Sqlite,
        #[cfg(feature = "mariadb")]
        Target::MariaDb { database: "app" },
    ];
    for definition in [
        "time DEFAULT '19:10'",
        "jsonb DEFAULT '[]'::jsonb",
        "bigint DEFAULT EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::bigint",
    ] {
        let desired = format!("CREATE TABLE settings (value {definition})");
        let schema = Schema::parse(&desired, Dialect::Postgres).unwrap();
        schema.validate_for(&[Target::Postgres], &options).unwrap();
        for target in targets {
            assert!(
                matches!(
                    schema.validate_for(&[target], &options),
                    Err(Error::TargetValidation { source, .. })
                        if matches!(source.as_ref(), Error::Unsupported(reason) if reason.contains("default"))
                ),
                "{definition:?} for {target:?}"
            );
        }
    }
}
