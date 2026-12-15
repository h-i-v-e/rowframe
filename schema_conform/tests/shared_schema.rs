#![cfg(feature = "sqlite")]

use rusqlite::{Connection, ErrorCode, params};
use schema_conform::{
    Dialect, Error, MigrationOptions, MigrationReport, Schema, SqliteArrayStorage,
    SqliteDateStorage, SqliteDecimalStorage, SqliteJsonStorage, SqliteOptions, SqliteTimeStorage,
    SqliteTimestampStorage, Target, sqlite,
};

fn assert_constraint(error: rusqlite::Error) {
    assert_eq!(
        error.sqlite_error_code(),
        Some(ErrorCode::ConstraintViolation),
        "{error}"
    );
}

#[test]
fn applies_one_parsed_schema_using_integer_and_julian_temporal_storage() {
    let schema = Schema::parse(
        "CREATE TABLE temporal (
            day DATE NOT NULL DEFAULT CURRENT_DATE,
            recorded_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            reported_at TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
        Dialect::Postgres,
    )
    .unwrap();
    let epoch = MigrationOptions {
        sqlite: SqliteOptions {
            date: SqliteDateStorage::UnixDays,
            timestamp: SqliteTimestampStorage::UnixSeconds,
            timestamp_with_time_zone: SqliteTimestampStorage::UnixMilliseconds,
            ..SqliteOptions::default()
        },
        ..MigrationOptions::default()
    };
    schema.validate_for(&[Target::Sqlite], &epoch).unwrap();
    let mut connection = Connection::open_in_memory().unwrap();
    sqlite::migrate_schema(&mut connection, &schema, &epoch).unwrap();
    let default_values: (bool, bool, bool) = connection
        .query_row(
            "INSERT INTO temporal DEFAULT VALUES
             RETURNING typeof(day) = 'integer' AND day = unixepoch(CURRENT_DATE) / 86400,
                       typeof(recorded_at) = 'integer' AND abs(recorded_at - unixepoch()) <= 1,
                       typeof(reported_at) = 'integer' AND abs(reported_at / 1000.0 - unixepoch()) <= 2",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(default_values, (true, true, true));
    assert_eq!(
        sqlite::migrate_schema(&mut connection, &schema, &epoch).unwrap(),
        MigrationReport::default()
    );

    let julian = MigrationOptions {
        sqlite: SqliteOptions {
            date: SqliteDateStorage::JulianDay,
            timestamp: SqliteTimestampStorage::JulianDay,
            timestamp_with_time_zone: SqliteTimestampStorage::JulianDay,
            ..SqliteOptions::default()
        },
        ..MigrationOptions::default()
    };
    let mut connection = Connection::open_in_memory().unwrap();
    sqlite::migrate_schema(&mut connection, &schema, &julian).unwrap();
    let default_values: (bool, bool, bool) = connection
        .query_row(
            "INSERT INTO temporal DEFAULT VALUES
             RETURNING typeof(day) = 'real' AND day = julianday(CURRENT_DATE),
                       typeof(recorded_at) = 'real' AND abs(recorded_at - julianday()) < 0.0001,
                       typeof(reported_at) = 'real' AND abs(reported_at - julianday()) < 0.0001",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(default_values, (true, true, true));
    assert_eq!(
        sqlite::migrate_schema(&mut connection, &schema, &julian).unwrap(),
        MigrationReport::default()
    );
}

#[test]
fn validates_integer_time_of_day_writes() {
    let sql = "CREATE TABLE opening_hours (opens_at TIME NOT NULL DEFAULT LOCALTIME);";
    for (storage, units_per_second) in [
        (SqliteTimeStorage::SecondsSinceMidnight, 1),
        (SqliteTimeStorage::MillisecondsSinceMidnight, 1_000),
    ] {
        let options = MigrationOptions {
            sqlite: SqliteOptions {
                time: storage,
                ..SqliteOptions::default()
            },
            ..MigrationOptions::default()
        };
        let mut connection = Connection::open_in_memory().unwrap();
        sqlite::migrate_with_options(
            &mut connection,
            sql,
            sqlite::SourceDialect::Postgres,
            &options,
        )
        .unwrap();
        let current_time: bool = connection
            .query_row(
                "INSERT INTO opening_hours DEFAULT VALUES
                 RETURNING typeof(opens_at) = 'integer'
                    AND abs(opens_at - (unixepoch() % 86400) * ?1) <= ?1",
                [units_per_second],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            current_time,
            "LOCALTIME used the wrong units for {storage:?}"
        );

        let end_of_day = 86_400 * units_per_second;
        connection
            .execute("INSERT INTO opening_hours VALUES (0), (?1)", [end_of_day])
            .unwrap();
        for invalid in [-1, end_of_day + 1] {
            assert_constraint(
                connection
                    .execute("INSERT INTO opening_hours VALUES (?1)", [invalid])
                    .unwrap_err(),
            );
        }
        assert_constraint(
            connection
                .execute("INSERT INTO opening_hours VALUES (1.5)", [])
                .unwrap_err(),
        );
    }
}

#[test]
fn opts_in_to_json_arrays_and_validates_the_shape_on_write() {
    let sql = "CREATE TABLE readings (samples INTEGER[], metadata JSONB);";
    let schema = Schema::parse(sql, Dialect::Postgres).unwrap();
    let defaults = MigrationOptions::default();
    let error = schema
        .validate_for(&[Target::Sqlite], &defaults)
        .unwrap_err();
    assert!(
        matches!(error, Error::TargetValidation { ref target, ref source, .. }
            if target == "SQLite" && source.to_string().contains("samples")),
        "{error}"
    );

    let options = MigrationOptions {
        sqlite: SqliteOptions {
            arrays: SqliteArrayStorage::JsonText,
            json: SqliteJsonStorage::ValidatedText,
            ..SqliteOptions::default()
        },
        ..MigrationOptions::default()
    };
    schema.validate_for(&[Target::Sqlite], &options).unwrap();
    let mut connection = Connection::open_in_memory().unwrap();
    sqlite::migrate_schema(&mut connection, &schema, &options).unwrap();
    let insert = "INSERT INTO readings (samples, metadata) VALUES (?1, ?2)";
    connection
        .execute(insert, params!["[[1, 2], [3, 4]]", r#"{"status":"ok"}"#])
        .unwrap();
    connection
        .execute("INSERT INTO readings DEFAULT VALUES", [])
        .unwrap();
    for (array, json) in [("{}", "{}"), ("[1,", "{}"), ("[1, 2]", "broken")] {
        assert_constraint(
            connection
                .execute(insert, params![array, json])
                .unwrap_err(),
        );
    }
    assert_eq!(
        sqlite::migrate_schema(&mut connection, &schema, &options).unwrap(),
        MigrationReport::default()
    );
}

#[test]
fn preserves_exact_decimal_digits_when_configured_as_text() {
    let schema = Schema::parse(
        "CREATE TABLE payments (
            amount NUMERIC(29, 9) NOT NULL DEFAULT 12345678901234567890.123456789
        );",
        Dialect::Postgres,
    )
    .unwrap();
    let options = MigrationOptions {
        sqlite: SqliteOptions {
            decimal: SqliteDecimalStorage::Text,
            ..SqliteOptions::default()
        },
        ..MigrationOptions::default()
    };
    let mut connection = Connection::open_in_memory().unwrap();
    sqlite::migrate_schema(&mut connection, &schema, &options).unwrap();
    let amount: (String, String) = connection
        .query_row(
            "INSERT INTO payments DEFAULT VALUES RETURNING typeof(amount), amount",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        amount,
        ("text".into(), "12345678901234567890.123456789".into())
    );
}

#[test]
fn refuses_to_change_timestamp_units_while_values_are_non_null() {
    let schema = Schema::parse(
        "CREATE TABLE activity (id BIGINT NOT NULL PRIMARY KEY, happened_at TIMESTAMP);",
        Dialect::Postgres,
    )
    .unwrap();
    let options = |storage| MigrationOptions {
        sqlite: SqliteOptions {
            timestamp: storage,
            ..SqliteOptions::default()
        },
        ..MigrationOptions::default()
    };
    let seconds = options(SqliteTimestampStorage::UnixSeconds);
    let milliseconds = options(SqliteTimestampStorage::UnixMilliseconds);
    let mut connection = Connection::open_in_memory().unwrap();
    sqlite::migrate_schema(&mut connection, &schema, &seconds).unwrap();
    connection
        .execute("INSERT INTO activity VALUES (1, -42), (2, NULL)", [])
        .unwrap();

    let error = sqlite::migrate_schema(&mut connection, &schema, &milliseconds).unwrap_err();
    assert!(
        matches!(error, Error::Unsupported(ref message) if message.contains("storage representation")
            && message.contains("happened_at")),
        "{error:?}"
    );
    let unchanged: i64 = connection
        .query_row("SELECT happened_at FROM activity WHERE id = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(unchanged, -42);

    connection
        .execute("UPDATE activity SET happened_at = NULL", [])
        .unwrap();
    let report = sqlite::migrate_schema(&mut connection, &schema, &milliseconds).unwrap();
    assert!(report.applied_statements > 0);
    let retained_rows: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE happened_at IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained_rows, 2);
    assert_eq!(
        sqlite::migrate_schema(&mut connection, &schema, &milliseconds).unwrap(),
        MigrationReport::default()
    );
}

#[test]
fn validates_a_portable_sqlite_schema_for_multiple_targets() {
    let schema = Schema::parse(
        "CREATE TABLE records (
            id BIGINT NOT NULL PRIMARY KEY,
            label VARCHAR(80) NOT NULL,
            priority SMALLINT NOT NULL DEFAULT 5
         );
         CREATE UNIQUE INDEX records_label_idx ON records (label);",
        Dialect::Sqlite,
    )
    .unwrap();
    let options = MigrationOptions::default();
    schema
        .validate_for(
            &[
                #[cfg(feature = "postgres")]
                Target::Postgres,
                Target::Sqlite,
                #[cfg(feature = "mariadb")]
                Target::MariaDb { database: "app" },
            ],
            &options,
        )
        .unwrap();
}

#[test]
#[cfg(feature = "mariadb")]
fn applies_a_native_mariadb_schema_to_sqlite() {
    let schema = Schema::parse(
        "CREATE DATABASE inventory;
         CREATE TABLE inventory.items (
             id INT NOT NULL AUTO_INCREMENT PRIMARY KEY,
             label VARCHAR(80) NOT NULL UNIQUE,
             priority SMALLINT NOT NULL DEFAULT 5,
             quantity BIGINT NOT NULL
         );",
        Dialect::MariaDb,
    )
    .unwrap();
    assert_eq!(schema.source_dialect(), Dialect::MariaDb);
    assert!(schema.managed_namespaces().unwrap().contains("public"));
    let options = MigrationOptions::default();
    schema.validate_for(&[Target::Sqlite], &options).unwrap();
    let mut connection = Connection::open_in_memory().unwrap();
    sqlite::migrate_schema(&mut connection, &schema, &options).unwrap();
    let item: (i64, i64) = connection
        .query_row(
            "INSERT INTO items (label, quantity) VALUES ('apples', 3) RETURNING id, priority",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(item, (1, 5));
    assert_constraint(
        connection
            .execute(
                "INSERT INTO items (label, quantity) VALUES ('apples', 5)",
                [],
            )
            .unwrap_err(),
    );
    assert_eq!(
        sqlite::migrate_schema(&mut connection, &schema, &options).unwrap(),
        MigrationReport::default()
    );
}

#[test]
fn preserves_native_sqlite_features_and_rejects_cross_target_projection() {
    let schema = Schema::parse(
        "CREATE TABLE entries (
            id INTEGER PRIMARY KEY,
            label TEXT COLLATE NOCASE NOT NULL CHECK (length(label) > 0),
            normalized TEXT GENERATED ALWAYS AS (lower(label)) STORED
        ) STRICT;
        CREATE UNIQUE INDEX entries_long_label_idx ON entries (lower(label))
            WHERE length(label) > 2;",
        Dialect::Sqlite,
    )
    .unwrap();
    let options = MigrationOptions::default();
    schema.validate_for(&[Target::Sqlite], &options).unwrap();
    #[cfg(any(feature = "postgres", feature = "mariadb"))]
    for (backend, name) in [
        #[cfg(feature = "postgres")]
        (Target::Postgres, "PostgreSQL"),
        #[cfg(feature = "mariadb")]
        (Target::MariaDb { database: "app" }, "MariaDB"),
    ] {
        let error = schema.validate_for(&[backend], &options).unwrap_err();
        assert!(
            matches!(error, Error::TargetValidation { ref target, ref source, .. }
                if target == name && matches!(source.as_ref(), Error::Unsupported(_))),
            "{error:?}"
        );
    }

    let mut connection = Connection::open_in_memory().unwrap();
    sqlite::migrate_schema(&mut connection, &schema, &options).unwrap();
    let normalized: String = connection
        .query_row(
            "INSERT INTO entries (label) VALUES ('Apples') RETURNING normalized",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(normalized, "apples");
    for invalid in ["", "APPLES"] {
        assert_constraint(
            connection
                .execute("INSERT INTO entries (label) VALUES (?1)", [invalid])
                .unwrap_err(),
        );
    }
    assert_eq!(
        sqlite::migrate_schema(&mut connection, &schema, &options).unwrap(),
        MigrationReport::default()
    );
}
