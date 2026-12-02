#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "sqlite")
))]

use schema_conform::schema::{ColumnType, IntegerWidth};
use schema_conform::{Dialect, QueryTypeError, QueryTypeOptions, ResultColumn, Schema};
#[cfg(feature = "postgres")]
use schema_conform::{QueryFunctionSignature, postgres};
#[cfg(feature = "sqlite")]
use schema_conform::{SqliteDateStorage, SqliteOptions, sqlite};

const SCHEMA_SQL: &str = "
    CREATE TABLE query_account (
        label varchar(80),
        id bigint PRIMARY KEY,
        balance numeric(10, 2),
        active boolean,
        opened_on date
    );
    CREATE TABLE query_event (
        id bigint PRIMARY KEY,
        score smallint,
        detail text
    );
";

#[cfg(feature = "postgres")]
const SMALL: ColumnType = ColumnType::Integer(IntegerWidth::Small);
#[cfg(all(feature = "postgres", feature = "sqlite"))]
const INTEGER: ColumnType = ColumnType::Integer(IntegerWidth::Regular);
const BIG: ColumnType = ColumnType::Integer(IntegerWidth::Big);
#[cfg(feature = "postgres")]
const NUMERIC: ColumnType = ColumnType::Decimal {
    precision: None,
    scale: None,
};
#[cfg(feature = "postgres")]
const AMOUNT: ColumnType = ColumnType::Decimal {
    precision: Some(10),
    scale: Some(2),
};

fn schema() -> Schema {
    Schema::parse(SCHEMA_SQL, Dialect::Postgres).unwrap()
}

#[test]
#[cfg(feature = "postgres")]
fn postgres_checks_parameters_used_only_by_predicates() {
    let schema = schema();
    assert!(matches!(
        postgres::infer_columns(&schema, "SELECT id FROM query_account WHERE $1 IS NULL"),
        Err(QueryTypeError::UnresolvedParameter {name}) if name == "$1"
    ));
    assert_columns(
        &postgres::infer_columns(
            &schema,
            "SELECT $1 AS lookup FROM query_account WHERE id = $1",
        )
        .unwrap(),
        &[("lookup", BIG)],
    );
}

#[test]
#[cfg(feature = "postgres")]
fn postgres_catalog_value_keywords_need_aliases() {
    let schema = schema();
    assert!(matches!(
        postgres::infer_columns(&schema, "SELECT current_role"),
        Err(QueryTypeError::MissingColumnAlias { position: 1, .. })
    ));
    assert_columns(
        &postgres::infer_columns(&schema, "SELECT current_schema AS namespace").unwrap(),
        &[("namespace", ColumnType::PostgresSpecific("name".into()))],
    );
}

#[test]
#[cfg(feature = "sqlite")]
fn sqlite_hexadecimal_literals_are_expressions() {
    let schema = schema();
    let storage = SqliteOptions::default();
    assert!(matches!(
        sqlite::infer_columns(&schema, "SELECT 0X12", &storage),
        Err(QueryTypeError::MissingColumnAlias { position: 1, .. })
    ));
    assert_columns(
        &sqlite::infer_columns(&schema, "SELECT 0X12 AS number, X'12' AS bytes", &storage).unwrap(),
        &[("number", BIG), ("bytes", ColumnType::Bytes)],
    );
}

fn assert_columns(columns: &[ResultColumn], expected: &[(&str, ColumnType)]) {
    assert_eq!(columns.len(), expected.len(), "{columns:?}");
    for (column, (name, column_type)) in columns.iter().zip(expected) {
        assert_eq!(&column.name, name);
        assert_eq!(&column.column_type, column_type, "{name}");
    }
}

#[test]
#[cfg(feature = "postgres")]
fn postgres_preserves_projection_order_and_declared_types() {
    let schema = Schema::parse(
        "
        CREATE SCHEMA reporting;
        CREATE TABLE reporting.\"Account\" (
            \"UserID\" uuid,
            userLabel varchar(80),
            amount numeric(10, 2),
            created_at timestamp(3) with time zone
        );
        ",
        Dialect::Postgres,
    )
    .unwrap();
    let columns = postgres::infer_columns(
        &schema,
        r#"SELECT a.USERLABEL AS Label, a.*, a."UserID" AS "ownerID" FROM reporting."Account" AS A"#,
    )
    .unwrap();
    assert_columns(
        &columns,
        &[
            ("label", ColumnType::Varchar(Some(80))),
            ("UserID", ColumnType::Uuid),
            ("userlabel", ColumnType::Varchar(Some(80))),
            ("amount", AMOUNT),
            (
                "created_at",
                ColumnType::Timestamp {
                    precision: Some(3),
                    with_time_zone: true,
                },
            ),
            ("ownerID", ColumnType::Uuid),
        ],
    );
}

#[test]
#[cfg(feature = "postgres")]
fn postgres_resolves_builtin_expression_and_aggregate_types() {
    let columns = postgres::infer_columns(
        &schema(),
        "
        SELECT
            a.id + 1 AS next_id,
            a.balance + 1 AS new_balance,
            a.active AND a.id > 2 AS eligible,
            LOWER(a.label) AS display_label,
            COALESCE(a.balance, CAST(0 AS numeric(10, 2))) AS stored_balance,
            CASE WHEN a.active THEN a.id ELSE 0 END AS selected_id,
            (SELECT MAX(e.score) FROM query_event AS e WHERE e.id = a.id) AS high_score
        FROM query_account AS a
        ",
    )
    .unwrap();
    assert_columns(
        &columns,
        &[
            ("next_id", BIG),
            ("new_balance", NUMERIC),
            ("eligible", ColumnType::Boolean),
            ("display_label", ColumnType::Text),
            ("stored_balance", AMOUNT),
            ("selected_id", BIG),
            ("high_score", SMALL),
        ],
    );

    let columns = postgres::infer_columns(
        &schema(),
        "
        SELECT COUNT(*) AS total, SUM(score) AS sum_score, SUM(id) AS sum_id,
               AVG(score) AS avg_score, MIN(detail) AS first_detail
        FROM query_event
        ",
    )
    .unwrap();
    assert_columns(
        &columns,
        &[
            ("total", BIG),
            ("sum_score", BIG),
            ("sum_id", NUMERIC),
            ("avg_score", NUMERIC),
            ("first_detail", ColumnType::Text),
        ],
    );
}

#[test]
#[cfg(all(feature = "postgres", feature = "sqlite"))]
fn both_dialects_resolve_ctes_derived_tables_and_set_operations() {
    let schema = schema();
    let sql = "
        WITH keys(event_id) AS (
            SELECT 1
            UNION ALL
            SELECT 2
        ),
        matching AS (
            SELECT keys.event_id, e.detail AS message
            FROM keys JOIN query_event AS e ON e.id = keys.event_id
        )
        SELECT picked.*, (SELECT COUNT(*) FROM matching) AS total
        FROM (SELECT event_id, message FROM matching) AS picked
    ";
    assert_columns(
        &postgres::infer_columns(&schema, sql).unwrap(),
        &[
            ("event_id", INTEGER),
            ("message", ColumnType::Text),
            ("total", BIG),
        ],
    );
    assert_columns(
        &sqlite::infer_columns(&schema, sql, &SqliteOptions::default()).unwrap(),
        &[
            ("event_id", BIG),
            ("message", ColumnType::Text),
            ("total", BIG),
        ],
    );
}

#[test]
#[cfg(all(feature = "postgres", feature = "sqlite"))]
fn each_target_preserves_its_join_wildcard_order() {
    let schema = schema();
    let sql = "
        SELECT *, e.*
        FROM (SELECT label, id FROM query_account) AS a
        LEFT JOIN (SELECT id, detail FROM query_event) AS e USING (id)
    ";
    assert_columns(
        &postgres::infer_columns(&schema, sql).unwrap(),
        &[
            ("id", BIG),
            ("label", ColumnType::Varchar(Some(80))),
            ("detail", ColumnType::Text),
            ("id", BIG),
            ("detail", ColumnType::Text),
        ],
    );
    assert_columns(
        &sqlite::infer_columns(&schema, sql, &SqliteOptions::default()).unwrap(),
        &[
            ("label", ColumnType::Text),
            ("id", BIG),
            ("detail", ColumnType::Text),
            ("id", BIG),
            ("detail", ColumnType::Text),
        ],
    );
}

#[test]
#[cfg(feature = "postgres")]
fn postgres_set_operations_reconcile_branch_types_and_names() {
    let columns = postgres::infer_columns(
        &schema(),
        "SELECT score AS metric FROM query_event UNION ALL SELECT id AS unused FROM query_account",
    )
    .unwrap();
    assert_columns(&columns, &[("metric", BIG)]);
}

#[test]
#[cfg(all(feature = "postgres", feature = "sqlite"))]
fn both_dialects_infer_insert_update_and_delete_returning() {
    let schema = schema();
    let options = SqliteOptions::default();
    for sql in [
        "INSERT INTO query_event (id, detail) VALUES (1, 'hello') RETURNING id, UPPER(detail) AS message",
        "UPDATE query_event SET detail = 'hello' RETURNING id, UPPER(detail) AS message",
        "DELETE FROM query_event RETURNING id, UPPER(detail) AS message",
    ] {
        let expected = [("id", BIG), ("message", ColumnType::Text)];
        assert_columns(&postgres::infer_columns(&schema, sql).unwrap(), &expected);
        assert_columns(
            &sqlite::infer_columns(&schema, sql, &options).unwrap(),
            &expected,
        );
    }
}

#[test]
#[cfg(feature = "postgres")]
fn postgres_infers_rows_from_data_modifying_ctes() {
    let columns = postgres::infer_columns(
        &schema(),
        "
        WITH changed AS (
            UPDATE query_event SET detail = 'changed' RETURNING *
        )
        SELECT changed.id, changed.detail FROM changed
        ",
    )
    .unwrap();
    assert_columns(&columns, &[("id", BIG), ("detail", ColumnType::Text)]);
}

#[test]
#[cfg(all(feature = "postgres", feature = "sqlite"))]
fn computed_output_requires_an_alias() {
    let schema = schema();
    let options = SqliteOptions::default();
    for sql in [
        "SELECT id, LOWER(detail) FROM query_event",
        "SELECT id, (detail || 'suffix') FROM query_event",
        "DELETE FROM query_event RETURNING id, 1 + 2",
    ] {
        for result in [
            postgres::infer_columns(&schema, sql),
            sqlite::infer_columns(&schema, sql, &options),
        ] {
            assert!(
                matches!(
                    result,
                    Err(QueryTypeError::MissingColumnAlias { position: 2, .. })
                ),
                "{sql}: {result:?}"
            );
        }
    }
}

#[test]
#[cfg(all(feature = "postgres", feature = "sqlite"))]
fn missing_alias_identifies_the_expanded_position_and_source_line() {
    let schema = schema();
    let sql = "
        SELECT e.*,
               e.id + 1
        FROM query_event AS e
    ";
    for result in [
        postgres::infer_columns(&schema, sql),
        sqlite::infer_columns(&schema, sql, &SqliteOptions::default()),
    ] {
        let Err(QueryTypeError::MissingColumnAlias {
            position,
            span: Some(span),
        }) = result
        else {
            panic!("expected a missing alias with a source location, got {result:?}");
        };
        assert_eq!(position, 4);
        assert_eq!(span.start_line, 3);
    }
}

#[test]
#[cfg(all(feature = "postgres", feature = "sqlite"))]
fn both_dialects_report_ambiguous_and_missing_bindings() {
    let schema = schema();
    let options = SqliteOptions::default();
    let ambiguous = "
        SELECT id FROM query_account AS a JOIN query_event AS e ON a.id = e.id
    ";
    for result in [
        postgres::infer_columns(&schema, ambiguous),
        sqlite::infer_columns(&schema, ambiguous, &options),
    ] {
        assert!(
            matches!(&result, Err(QueryTypeError::AmbiguousColumn { name }) if name == "id"),
            "{result:?}"
        );
    }

    for result in [
        postgres::infer_columns(&schema, "SELECT missing FROM query_event"),
        sqlite::infer_columns(&schema, "SELECT missing FROM query_event", &options),
    ] {
        assert!(
            matches!(&result, Err(QueryTypeError::UnknownColumn { name }) if name == "missing"),
            "{result:?}"
        );
    }

    for result in [
        postgres::infer_columns(&schema, "SELECT * FROM absent_table"),
        sqlite::infer_columns(&schema, "SELECT * FROM absent_table", &options),
    ] {
        assert!(
            matches!(&result, Err(QueryTypeError::UnknownTable { name }) if name.contains("absent_table")),
            "{result:?}"
        );
    }
}

#[test]
#[cfg(all(feature = "postgres", feature = "sqlite"))]
fn both_dialects_require_one_statement() {
    let schema = schema();
    let sql = "SELECT id FROM query_account; SELECT id FROM query_event";
    for result in [
        postgres::infer_columns(&schema, sql),
        sqlite::infer_columns(&schema, sql, &SqliteOptions::default()),
    ] {
        assert!(
            matches!(result, Err(QueryTypeError::StatementCount { count: 2 })),
            "{result:?}"
        );
    }
}

#[test]
#[cfg(feature = "sqlite")]
fn sqlite_uses_configured_target_storage_types() {
    let schema = schema();
    let sql = "SELECT opened_on, label, active FROM main.query_account";
    assert_columns(
        &sqlite::infer_columns(&schema, sql, &SqliteOptions::default()).unwrap(),
        &[
            ("opened_on", ColumnType::Text),
            ("label", ColumnType::Text),
            ("active", BIG),
        ],
    );
    let options = SqliteOptions {
        date: SqliteDateStorage::UnixDays,
        ..SqliteOptions::default()
    };
    assert_columns(
        &sqlite::infer_columns(&schema, sql, &options).unwrap(),
        &[
            ("opened_on", BIG),
            ("label", ColumnType::Text),
            ("active", BIG),
        ],
    );
    let options = SqliteOptions {
        date: SqliteDateStorage::JulianDay,
        ..SqliteOptions::default()
    };
    assert_columns(
        &sqlite::infer_columns(&schema, sql, &options).unwrap(),
        &[
            ("opened_on", ColumnType::Double),
            ("label", ColumnType::Text),
            ("active", BIG),
        ],
    );
}

#[test]
#[cfg(feature = "sqlite")]
fn sqlite_uses_native_column_metadata_and_builtin_result_types() {
    let schema = Schema::parse(
        r#"
        CREATE TABLE "Reading" ("ProbeID" INTEGER, value REAL, tag TEXT, data BLOB) STRICT;
        "#,
        Dialect::Sqlite,
    )
    .unwrap();
    let columns = sqlite::infer_columns(
        &schema,
        "
        SELECT r.*, DATE('2026-12-03') AS date_text, r.value IS NOT NULL AS has_value,
               LENGTH(r.tag) AS tag_length, CAST(r.tag AS INTEGER) AS cast_tag
        FROM MAIN.rEaDiNg AS r
        ",
        &SqliteOptions::default(),
    )
    .unwrap();
    assert_columns(
        &columns,
        &[
            ("ProbeID", BIG),
            ("value", ColumnType::Double),
            ("tag", ColumnType::Text),
            ("data", ColumnType::Bytes),
            ("date_text", ColumnType::Text),
            ("has_value", BIG),
            ("tag_length", BIG),
            ("cast_tag", BIG),
        ],
    );
}

#[test]
#[cfg(feature = "sqlite")]
fn sqlite_rejects_a_dynamic_result_and_accepts_an_explicit_storage_cast() {
    let schema = schema();
    let options = SqliteOptions::default();
    for (sql, output) in [
        ("SELECT balance FROM query_account", "balance"),
        ("SELECT id + 1 AS next_id FROM query_account", "next_id"),
        (
            "SELECT CASE WHEN active THEN id ELSE label END AS mixed FROM query_account",
            "mixed",
        ),
    ] {
        let result = sqlite::infer_columns(&schema, sql, &options);
        assert!(
            matches!(&result, Err(QueryTypeError::IndeterminateColumnType { name }) if name == output),
            "{sql}: {result:?}"
        );
    }

    let columns = sqlite::infer_columns(
        &schema,
        "SELECT CAST(CASE WHEN active THEN id ELSE label END AS TEXT) AS normalized FROM query_account",
        &options,
    )
    .unwrap();
    assert_columns(&columns, &[("normalized", ColumnType::Text)]);
}

#[test]
#[cfg(feature = "sqlite")]
fn sqlite_expression_inference_matches_bundled_storage_classes() {
    use rusqlite::types::Type;

    let schema = schema();
    let options = SqliteOptions::default();
    let database = rusqlite::Connection::open_in_memory().unwrap();
    for (expression, column_type, storage_class) in [
        ("1 + 2", BIG, Type::Integer),
        ("9223372036854775807 + 1", ColumnType::Double, Type::Real),
        ("-(9223372036854775808)", BIG, Type::Integer),
        ("5 % 2.0", ColumnType::Double, Type::Real),
        ("0x12", BIG, Type::Integer),
        ("substr(x'12', 1)", ColumnType::Bytes, Type::Blob),
        ("CAST('3' AS charint)", BIG, Type::Integer),
        (
            "unixepoch('2000-01-01', 'subsec')",
            ColumnType::Double,
            Type::Real,
        ),
        ("abs('5')", ColumnType::Double, Type::Real),
        ("ifnull(NULL, 'name')", ColumnType::Text, Type::Text),
        ("iif(1, 2, NULL)", BIG, Type::Integer),
        ("SUM(5)", BIG, Type::Integer),
        ("ROW_NUMBER() OVER (ORDER BY 1)", BIG, Type::Integer),
    ] {
        let sql = format!("SELECT {expression} AS result");
        let columns = sqlite::infer_columns(&schema, &sql, &options)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_columns(&columns, &[("result", column_type)]);
        let actual = database
            .query_row(&sql, [], |row| {
                row.get_ref(0).map(|value| value.data_type())
            })
            .unwrap();
        assert_eq!(actual, storage_class, "{sql}");
    }
}

#[test]
#[cfg(feature = "postgres")]
fn postgres_options_supply_search_path_parameter_types_and_function_signatures() {
    let schema = Schema::parse(
        "
        CREATE SCHEMA reporting;
        CREATE TABLE reporting.account (id bigint);
        CREATE TABLE public.account (id text);
        ",
        Dialect::Postgres,
    )
    .unwrap();
    let options = QueryTypeOptions {
        search_path: vec!["reporting".into(), "public".into()],
        parameter_types: [("$1".into(), ColumnType::Uuid)].into(),
        functions: vec![QueryFunctionSignature {
            schema: "reporting".into(),
            name: "describe_account".into(),
            args: vec![BIG],
            output: ColumnType::Text,
        }],
    };
    let columns = postgres::infer_columns_with_options(
        &schema,
        "SELECT id, $1 AS requested, describe_account(id) AS description FROM account",
        &options,
    )
    .unwrap();
    assert_columns(
        &columns,
        &[
            ("id", BIG),
            ("requested", ColumnType::Uuid),
            ("description", ColumnType::Text),
        ],
    );
}

#[test]
#[cfg(feature = "sqlite")]
fn sqlite_options_supply_parameter_types() {
    let query_options = QueryTypeOptions {
        parameter_types: [("?1".into(), ColumnType::Text)].into(),
        ..QueryTypeOptions::default()
    };
    let columns = sqlite::infer_columns_with_options(
        &schema(),
        "SELECT ?1 AS supplied",
        &SqliteOptions::default(),
        &query_options,
    )
    .unwrap();
    assert_columns(&columns, &[("supplied", ColumnType::Text)]);
}

#[test]
#[cfg(feature = "postgres")]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn postgres_inference_matches_prepared_result_metadata() {
    use ::postgres::{Client, NoTls, types::Type};

    let url = std::env::var("SCHEMA_CONFORM_TEST_DATABASE_URL")
        .expect("set SCHEMA_CONFORM_TEST_DATABASE_URL to a disposable PostgreSQL database");
    let mut client = Client::connect(&url, NoTls).unwrap();
    let mut transaction = client.transaction().unwrap();
    transaction
        .batch_execute(&SCHEMA_SQL.replace("CREATE TABLE", "CREATE TEMP TABLE"))
        .unwrap();
    let schema = schema();
    for (sql, expected) in [
        (
            "SELECT a.id + 1 AS next_id, a.balance * 2 AS subtotal, LOWER(a.label) AS label,
                    COALESCE(a.active, FALSE) AS active, a.opened_on
             FROM query_account AS a",
            &[
                ("next_id", BIG, Type::INT8),
                ("subtotal", NUMERIC, Type::NUMERIC),
                ("label", ColumnType::Text, Type::TEXT),
                ("active", ColumnType::Boolean, Type::BOOL),
                ("opened_on", ColumnType::Date, Type::DATE),
            ][..],
        ),
        (
            "SELECT COUNT(*) AS total, SUM(score) AS sum_score, AVG(score) AS avg_score,
                    MIN(score) AS min_score
             FROM query_event",
            &[
                ("total", BIG, Type::INT8),
                ("sum_score", BIG, Type::INT8),
                ("avg_score", NUMERIC, Type::NUMERIC),
                ("min_score", SMALL, Type::INT2),
            ][..],
        ),
        (
            "INSERT INTO query_event (id) VALUES (1) RETURNING *, 1.0::real AS marker",
            &[
                ("id", BIG, Type::INT8),
                ("score", SMALL, Type::INT2),
                ("detail", ColumnType::Text, Type::TEXT),
                ("marker", ColumnType::Real, Type::FLOAT4),
            ][..],
        ),
    ] {
        let inferred = postgres::infer_columns(&schema, sql).unwrap();
        let prepared = transaction.prepare(sql).unwrap();
        assert_eq!(inferred.len(), expected.len());
        assert_eq!(prepared.columns().len(), expected.len());
        for ((actual, live), (name, column_type, native_type)) in
            inferred.iter().zip(prepared.columns()).zip(expected)
        {
            assert_eq!(&actual.name, name);
            assert_eq!(&actual.column_type, column_type);
            assert_eq!(live.name(), *name);
            assert_eq!(live.type_(), native_type);
        }
    }

    let sql = "SELECT label, balance, balance::numeric(12, 3) AS rounded,
                      COALESCE(balance, 0::numeric(10, 2)) AS fallback
               FROM query_account";
    let columns = postgres::infer_columns(&schema, sql).unwrap();
    let prepared = transaction.prepare(sql).unwrap();
    let expected = [
        (
            "label",
            ColumnType::Varchar(Some(80)),
            "character varying(80)",
        ),
        ("balance", AMOUNT, "numeric(10,2)"),
        (
            "rounded",
            ColumnType::Decimal {
                precision: Some(12),
                scale: Some(3),
            },
            "numeric(12,3)",
        ),
        ("fallback", AMOUNT, "numeric(10,2)"),
    ];
    assert_eq!(columns.len(), expected.len());
    assert_eq!(prepared.columns().len(), expected.len());
    for ((inferred, described), (name, ty, formatted)) in
        columns.iter().zip(prepared.columns()).zip(expected)
    {
        assert_eq!(inferred.name, name);
        assert_eq!(described.name(), name);
        assert_eq!(inferred.column_type, ty);
        let native: String = transaction
            .query_one(
                "SELECT pg_catalog.format_type($1, $2)",
                &[&described.type_().oid(), &described.type_modifier()],
            )
            .unwrap()
            .get(0);
        assert_eq!(native, formatted);
    }
    transaction.rollback().unwrap();
}
