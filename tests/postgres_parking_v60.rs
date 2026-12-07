#![cfg(feature = "postgres-exceptions")]

use std::{env, fs};

use postgres::error::SqlState;
use postgres::{Client, Config, NoTls};
use schema_conform::postgres::{
    DeferredPostgresObject, ExceptionMode, ExceptionOptions, migrate_schema,
    migrate_with_exceptions, plan_schema,
};
use schema_conform::{Error, MigrationOptions, MigrationReport, Schema};

fn connect(database: &str) -> Client {
    let port = env::var("SCHEMA_CONFORM_PARKING_V60_PORT")
        .expect("run tests/fixtures/parking_v60/run.sh")
        .parse::<u16>()
        .expect("parse disposable fixture port");
    let password =
        env::var("SCHEMA_CONFORM_PARKING_V60_PASSWORD").expect("read disposable fixture password");
    Config::new()
        .host("127.0.0.1")
        .port(port)
        .user("postgres")
        .password(password)
        .dbname(database)
        .connect(NoTls)
        .unwrap_or_else(|error| postgres_failure(&error, "connect to disposable fixture"))
}

fn checked<T>(result: Result<T, Error>, stage: &str) -> T {
    result.unwrap_or_else(|error| {
        // Error messages can embed the privately sourced declarations.
        match error {
            Error::InvalidSchema(_) => panic!("{stage} failed with an invalid schema"),
            Error::Unsupported(_) => panic!("{stage} failed with an unsupported schema or change"),
            Error::Database { source, .. } => postgres_failure(&source, stage),
            _ => panic!("{stage} failed with a schema_conform exception"),
        }
    })
}

fn postgres_failure(error: &postgres::Error, stage: &str) -> ! {
    match error.code() {
        Some(code) => panic!("{stage} failed with PostgreSQL SQLSTATE {}", code.code()),
        None => panic!("{stage} failed with a PostgreSQL connection error"),
    }
}

fn assert_no_relational_changes(client: &mut Client, schema: &Schema, options: &MigrationOptions) {
    let plan = checked(plan_schema(client, schema, options), "no-op preview");
    assert_eq!(plan.operations.len(), 0, "preview contains relational DDL");
    assert_eq!(
        plan.skipped_drops.len(),
        0,
        "preview contains skipped drops"
    );
    let mut functions = 0;
    let mut triggers = 0;
    for deferred in plan.deferred_native_objects {
        match deferred {
            DeferredPostgresObject::Function { .. } => functions += 1,
            DeferredPostgresObject::Trigger { .. } => triggers += 1,
            _ => panic!("unexpected deferred object kind"),
        }
    }
    assert_eq!((functions, triggers), (4, 28));
}

fn add_canaries(client: &mut Client) {
    let site_id: i64 = client
        .query_one(
            "INSERT INTO public.parking_site (name, slug, windcave_environment, updated_at)
             VALUES ('V60 Reconciliation Fixture', 'v60-reconciliation-fixture', 'uat', 'epoch')
             RETURNING id",
            &[],
        )
        .unwrap_or_else(|error| {
            postgres_failure(
                &error,
                "insert parking-site canary through its owned serial default",
            )
        })
        .get(0);
    assert!(site_id > 0);
    let updated_by_trigger: bool = client
        .query_one(
            "UPDATE public.parking_site SET name = name || ' updated' WHERE id = $1
             RETURNING updated_at > 'epoch'::timestamptz",
            &[&site_id],
        )
        .unwrap_or_else(|error| postgres_failure(&error, "update parking-site canary"))
        .get(0);
    assert!(updated_by_trigger, "parking-site trigger did not fire");
    client
        .execute(
            "INSERT INTO public.site_payment_alert_recipient (parking_site_id, email)
             VALUES ($1, 'fixture@example.invalid')",
            &[&site_id],
        )
        .unwrap_or_else(|error| postgres_failure(&error, "insert a related recipient canary"));
    let rejected = client
        .execute(
            "INSERT INTO public.entervo_prebooking_configuration (parking_site_id, pay_calc_option)
             VALUES ($1, -1)",
            &[&site_id],
        )
        .expect_err("NOT VALID check should still reject new invalid rows");
    assert_eq!(rejected.code(), Some(&SqlState::CHECK_VIOLATION));
    client
        .execute(
            "INSERT INTO public.entervo_prebooking_configuration (parking_site_id, pay_calc_option)
             VALUES ($1, 0)",
            &[&site_id],
        )
        .unwrap_or_else(|error| {
            postgres_failure(&error, "insert valid prebooking configuration canary")
        });
}

#[derive(PartialEq, Eq)]
struct DataFingerprint {
    objects: Vec<(String, i64, String)>,
}

impl DataFingerprint {
    fn read(client: &mut Client) -> Self {
        let relations = client
            .query(
                "SELECT c.relname::text, quote_ident(c.relname), c.relkind::text
                 FROM pg_catalog.pg_class AS c
                 JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'public' AND c.relkind IN ('r', 'S')
                   AND NOT EXISTS (
                       SELECT FROM pg_catalog.pg_depend AS d
                       WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                         AND d.deptype = 'e' AND d.refclassid = 'pg_extension'::regclass
                   )
                 ORDER BY c.relname",
                &[],
            )
            .unwrap_or_else(|error| {
                postgres_failure(&error, "list application tables and owned sequences")
            });
        let objects = relations
            .iter()
            .map(|relation| {
                let name = relation.get(0);
                let quoted: &str = relation.get(1);
                let kind: &str = relation.get(2);
                let sql = if kind == "S" {
                    format!(
                        "SELECT 0::bigint, md5(last_value::text || ':' || log_cnt::text || ':' || is_called::text)
                         FROM public.{quoted}"
                    )
                } else {
                    format!(
                        "SELECT count(*), md5(coalesce(string_agg(hash, '' ORDER BY hash), ''))
                         FROM (SELECT md5(to_jsonb(t)::text) AS hash FROM public.{quoted} AS t) AS rows"
                    )
                };
                let result = client.query_one(&sql, &[]).unwrap_or_else(|error| postgres_failure(&error, "fingerprint app data"));
                (name, result.get(0), result.get(1))
            })
            .collect();
        Self { objects }
    }

    fn assert_unchanged(&self, client: &mut Client) {
        assert!(self.objects.iter().map(|entry| entry.1).sum::<i64>() >= 3);
        assert!(self == &Self::read(client), "app rows or sequences changed");
    }
}

fn assert_postgis_intact(client: &mut Client, initial_count: i64) {
    let count: i64 = client
        .query_one("SELECT count(*) FROM public.spatial_ref_sys", &[])
        .unwrap_or_else(|error| {
            postgres_failure(&error, "PostGIS extension-owned table still exists")
        })
        .get(0);
    assert_eq!(count, initial_count);
}

#[test]
#[ignore = "requires a V1–V60 Parking checkout and disposable PostGIS 17 fixture"]
fn parking_v60_replay_matches_fresh_install() {
    let declaration_path = env::var_os("SCHEMA_CONFORM_PARKING_V60_DDL")
        .expect("run tests/fixtures/parking_v60/run.sh");
    let sql = fs::read_to_string(declaration_path).expect("read V60 schema declaration");
    let schema = checked(
        Schema::parse_postgres_with_external_types(&sql, &["public.geography"]),
        "schema declaration",
    );
    assert_eq!(checked(schema.tables(), "table enumeration").len(), 116);
    let options = MigrationOptions {
        allow_drops: true,
        ..MigrationOptions::default()
    };

    let mut replay = connect("parking_v60_replay");
    let initial_extension_rows: i64 = replay
        .query_one("SELECT count(*) FROM public.spatial_ref_sys", &[])
        .unwrap_or_else(|error| {
            postgres_failure(&error, "find preinstalled PostGIS extension table")
        })
        .get(0);
    assert!(initial_extension_rows > 0);
    add_canaries(&mut replay);
    let replay_fingerprint = DataFingerprint::read(&mut replay);
    assert_no_relational_changes(&mut replay, &schema, &options);
    assert_eq!(
        checked(
            migrate_schema(&mut replay, &schema, &options),
            "adopted reconciliation"
        ),
        MigrationReport::default(),
    );
    replay_fingerprint.assert_unchanged(&mut replay);
    assert_postgis_intact(&mut replay, initial_extension_rows);
    println!("V60 replay adoption previewed zero relational DDL and applied zero statements");

    let mut fresh = connect("parking_v60_fresh");
    let mut exception_options = ExceptionOptions::new("parking_v60_fixture");
    exception_options.mode = ExceptionMode::FreshInstall;
    let installed = checked(
        migrate_with_exceptions(&mut fresh, &schema, &options, &exception_options, &[]),
        "fresh installation",
    );
    assert!(installed.migration.applied_statements > 0);
    println!(
        "V60 fresh installation applied {} DDL statements",
        installed.migration.applied_statements
    );
    assert!(installed.migration.skipped_drops.is_empty());
    add_canaries(&mut fresh);
    let fresh_fingerprint = DataFingerprint::read(&mut fresh);
    assert_no_relational_changes(&mut fresh, &schema, &options);
    assert_eq!(
        checked(
            migrate_schema(&mut fresh, &schema, &options),
            "populated fresh reconciliation"
        ),
        MigrationReport::default(),
    );
    fresh_fingerprint.assert_unchanged(&mut fresh);
    assert_postgis_intact(&mut fresh, initial_extension_rows);
    println!(
        "Populated V60 fresh installation converged, and both databases preserved app data and sequences"
    );
}
