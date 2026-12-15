#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline", feature = "sqlite")
))]

use schema_conform::schema::{ColumnType, IntegerWidth};
use schema_conform::{Dialect, QueryTypeError, QueryTypeOptions, ResultColumn, Schema};
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
use schema_conform::{QueryFunctionSignature, RowBound, postgres};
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

#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
const SMALL: ColumnType = ColumnType::Integer(IntegerWidth::Small);
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
const INTEGER: ColumnType = ColumnType::Integer(IntegerWidth::Regular);
const BIG: ColumnType = ColumnType::Integer(IntegerWidth::Big);
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
const NUMERIC: ColumnType = ColumnType::Decimal {
    precision: None,
    scale: None,
};
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
const AMOUNT: ColumnType = ColumnType::Decimal {
    precision: Some(10),
    scale: Some(2),
};

fn schema() -> Schema {
    Schema::parse(SCHEMA_SQL, Dialect::Postgres).unwrap()
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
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
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_describes_declared_enum_columns_casts_and_returning() {
    let schema = Schema::parse_postgres_with_external_types(
        "CREATE SCHEMA app;
         CREATE TYPE app.booking_state AS ENUM ('held', 'confirmed');
         CREATE TYPE app.other_state AS ENUM ('held');
         CREATE TABLE app.bookings (
             state app.booking_state NOT NULL DEFAULT 'held'::app.booking_state,
             history app.booking_state[] DEFAULT '{}'::app.booking_state[]
         );",
        &["app.booking_state"],
    )
    .unwrap();
    let state = ColumnType::PostgresSpecific("app.booking_state".into());
    let history = ColumnType::Array(Box::new(state.clone()));

    let options = QueryTypeOptions {
        search_path: vec!["app".into()],
        ..Default::default()
    };
    let selected = postgres::describe_query(
        &schema,
        "SELECT state, history, CAST($2 AS app.booking_state) AS cast_state
         FROM bookings WHERE state = $1 AND history = CAST($3 AS booking_state[])",
        &options,
    )
    .unwrap();
    assert_eq!(selected.parameter_types["$1"], state);
    assert_eq!(selected.parameter_types["$2"], state);
    assert_eq!(selected.parameter_types["$3"], history);
    assert_eq!(selected.columns[0].column_type, state);
    assert!(!selected.columns[0].nullable);
    assert_eq!(selected.columns[1].column_type, history);
    assert_eq!(selected.columns[2].column_type, state);

    let inserted = postgres::describe_query(
        &schema,
        "INSERT INTO app.bookings (state, history) VALUES ($1, ARRAY[CAST($2 AS app.booking_state)])
         RETURNING state, history, coalesce(NULL, state) AS current_state",
        &options,
    )
    .unwrap();
    assert_eq!(inserted.parameter_types["$1"], state);
    assert_eq!(inserted.parameter_types["$2"], state);
    assert_eq!(inserted.columns[0].column_type, state);
    assert_eq!(inserted.columns[1].column_type, history);
    assert_eq!(inserted.columns[2].column_type, state);

    assert!(
        postgres::infer_columns(&schema, "SELECT CAST(NULL AS app.misspelled) AS state").is_err()
    );
    assert!(
        postgres::infer_columns(
            &schema,
            "SELECT state FROM app.bookings WHERE state = 'held'::app.other_state"
        )
        .is_err()
    );
    assert!(
        postgres::infer_columns(&schema, "SELECT state::integer AS state FROM app.bookings")
            .is_err()
    );
    assert!(
        postgres::infer_columns(
            &schema,
            "INSERT INTO app.bookings (state) VALUES ('held'::app.other_state) RETURNING state"
        )
        .is_err()
    );
    assert!(
        Schema::parse(
            "CREATE TABLE invalid (state app.booking_state)",
            Dialect::Postgres
        )
        .is_err()
    );
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_preserves_external_type_modifiers_without_using_them_for_parameters() {
    let sql =
        "CREATE TABLE location (geom public.geometry(Point, 4326), history public.geometry[])";
    assert!(Schema::parse(sql, Dialect::Postgres).is_err());
    let schema = Schema::parse_postgres_with_external_types(sql, &["geometry"]).unwrap();
    let geom = ColumnType::PostgresSpecific("public.geometry".into());
    let history = ColumnType::Array(Box::new(geom.clone()));
    let description = postgres::describe_query(
        &schema,
        "INSERT INTO location VALUES ($1, CAST($2 AS public.geometry[]))
         RETURNING geom, history, CAST($3 AS geometry(Point, 4326)) AS other",
        &QueryTypeOptions::default(),
    )
    .unwrap();
    let point = ColumnType::PostgresSpecific("public.geometry(point,4326)".into());
    assert_eq!(description.columns[0].column_type, point);
    assert_eq!(description.columns[1].column_type, history);
    assert_eq!(description.columns[2].column_type, point);
    assert_eq!(description.parameter_types["$1"], geom);
    assert_eq!(description.parameter_types["$2"], history);
    assert_eq!(description.parameter_types["$3"], geom);

    assert_eq!(
        Schema::canonical_postgres_custom_type_name("\"Booking.App\".STATE").unwrap(),
        "\"Booking.App\".state"
    );
    assert_eq!(
        ColumnType::parse_postgres_builtin("INT4[]"),
        Some(ColumnType::Array(Box::new(INTEGER)))
    );
    let native = Schema::parse(
        "CREATE TABLE identifier (value pg_catalog.name)",
        Dialect::Postgres,
    )
    .unwrap();
    let description = postgres::describe_query(
        &native,
        "SELECT value, CAST($1 AS pg_catalog.name) AS other FROM identifier WHERE value = $2",
        &QueryTypeOptions::default(),
    )
    .unwrap();
    let name = ColumnType::PostgresSpecific("name".into());
    assert_eq!(description.columns[0].column_type, name);
    assert_eq!(description.parameter_types["$1"], name);
    assert_eq!(description.parameter_types["$2"], name);
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_describes_qualified_extension_types() {
    use schema_conform::schema::PostgresExtension;

    let schema = Schema::parse_postgres_for_queries(
        r#"
        CREATE SCHEMA "Spatial(ext)";
        CREATE EXTENSION IF NOT EXISTS postgis WITH SCHEMA "Spatial(ext)";
        CREATE TABLE place (
            point "Spatial(ext)".geometry(Point, 4326) NOT NULL,
            path "Spatial(ext)".geometry(LineString, 3857),
            history "Spatial(ext)".geometry(Point, 4326)[]
        );
        "#,
        &[],
        &[PostgresExtension {
            name: "postgis",
            default_schema: "public",
            fixed_schema: false,
            types: &["geometry"],
        }],
    )
    .unwrap();
    let external: Vec<_> = schema.postgres_external_types().collect();
    assert_eq!(external.len(), 1);
    let qualified = r#""Spatial(ext)".geometry"#;
    assert_eq!(external[0].sql_name, qualified);
    assert_eq!(external[0].extension, Some("postgis"));
    let geom = ColumnType::PostgresSpecific(qualified.into());
    let point = ColumnType::PostgresSpecific(format!("{qualified}(point,4326)"));
    let description = postgres::describe_query(
        &schema,
        r#"INSERT INTO place (point, path) VALUES ($1, $1)
           RETURNING point, history, coalesce(point, path) AS merged,
           point::"Spatial(ext)".geometry(Point, 4326) AS cast"#,
        &QueryTypeOptions::default(),
    )
    .unwrap();
    assert_eq!(point.postgres_base_type_name(), Some(qualified));
    assert_eq!(description.parameter_types["$1"], geom);
    assert_eq!(description.columns[0].column_type, point);
    assert_eq!(
        description.columns[1].column_type,
        ColumnType::Array(Box::new(point.clone()))
    );
    assert_eq!(description.columns[2].column_type, geom);
    assert_eq!(description.columns[3].column_type, point);
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_rejects_a_different_schema_for_a_fixed_extension() {
    use schema_conform::schema::PostgresExtension;

    let topology = PostgresExtension {
        name: "postgis_topology",
        default_schema: "topology",
        fixed_schema: true,
        types: &["topogeometry"],
    };
    assert!(matches!(
        Schema::parse_postgres_for_queries(
            "CREATE EXTENSION postgis_topology WITH SCHEMA spatial",
            &[],
            &[topology],
        ),
        Err(schema_conform::Error::InvalidSchema(message))
            if message.contains("requires schema topology")
    ));
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_preserves_types_nullability_and_used_parameters() {
    let mut options = QueryTypeOptions::default();
    options.parameter_types.insert("$1".into(), BIG);
    options.parameter_types.insert("$4".into(), BIG);
    let description = postgres::describe_query(
        &schema(),
        "
        SELECT a.id AS account_id, a.label, e.*,
               $1 AS hinted, $2::bigint AS explicit_cast,
               (SELECT id FROM query_event WHERE id = $3) AS scalar,
               '$9' AS quoted, $$ $8 $$ AS dollar_quoted,
               1 AS constant, NULL AS absent, e.id IS NOT NULL AS matched
        FROM query_account AS a LEFT JOIN query_event AS e ON e.id = a.id
        WHERE a.id = $2 AND $1 IS NOT NULL AND $5::uuid IS NULL /* $6 */
        ",
        &options,
    )
    .unwrap();

    assert_eq!(description.parameters, ["$1", "$2", "$3", "$5"]);
    assert_eq!(
        description.parameter_types,
        [
            ("$1".into(), BIG),
            ("$2".into(), BIG),
            ("$3".into(), BIG),
            ("$5".into(), ColumnType::Uuid),
        ]
        .into(),
    );
    assert_eq!(
        description
            .columns
            .iter()
            .map(|column| (column.name.as_str(), &column.column_type, column.nullable))
            .collect::<Vec<_>>(),
        [
            ("account_id", &BIG, false),
            ("label", &ColumnType::Varchar(Some(80)), true),
            ("id", &BIG, true),
            ("score", &SMALL, true),
            ("detail", &ColumnType::Text, true),
            ("hinted", &BIG, true),
            ("explicit_cast", &BIG, true),
            ("scalar", &BIG, true),
            ("quoted", &ColumnType::Text, false),
            ("dollar_quoted", &ColumnType::Text, false),
            ("constant", &INTEGER, false),
            ("absent", &ColumnType::Text, true),
            ("matched", &ColumnType::Boolean, false),
        ]
    );
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_resolves_reused_slots_in_nullable_predicates() {
    let description = postgres::describe_query(
        &schema(),
        "SELECT id, $2 AS input FROM query_event
         WHERE id = $1 AND ($2 IS NULL OR detail IS NOT DISTINCT FROM $2)",
        &QueryTypeOptions::default(),
    )
    .unwrap();

    assert_eq!(description.parameters, ["$1", "$2"]);
    assert_eq!(
        description.parameter_types,
        [("$1".into(), BIG), ("$2".into(), ColumnType::Text)].into(),
    );
    assert_eq!(description.row_bound, RowBound::AtMostOne);
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_resolves_slots_in_returning_statements() {
    let schema = schema();
    for sql in [
        "INSERT INTO query_event (id, score, detail) VALUES ($1, $2, $3)
         RETURNING id, score, $3 AS input",
        "UPDATE query_event SET score = $2, detail = $3 WHERE id = $1
         RETURNING id, score, $3 AS input",
    ] {
        let description = postgres::describe_query(&schema, sql, &QueryTypeOptions::default())
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert!(description.returns_rows);
        assert_eq!(description.parameters, ["$1", "$2", "$3"]);
        assert_eq!(
            description.parameter_types,
            [
                ("$1".into(), BIG),
                ("$2".into(), SMALL),
                ("$3".into(), ColumnType::Text),
            ]
            .into(),
        );
        assert_eq!(description.row_bound, RowBound::AtMostOne);
    }
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_bounds_returning_mutations() {
    let schema = Schema::parse(
        "CREATE TABLE entries (id bigint PRIMARY KEY, label text, sequence integer, token integer,
             UNIQUE (label, sequence));
         CREATE TABLE source (id bigint PRIMARY KEY, entry_id bigint);
         CREATE UNIQUE INDEX entries_token ON entries (token);",
        Dialect::Postgres,
    )
    .unwrap();
    let by_key = [
        "INSERT INTO entries DEFAULT VALUES RETURNING id",
        "INSERT INTO entries (id, label) VALUES ($1, DEFAULT) RETURNING id",
        "INSERT INTO entries (id, label) VALUES ($1, 'new') ON CONFLICT DO NOTHING RETURNING id",
        "INSERT INTO entries (id, label) VALUES ($1, 'new')
         ON CONFLICT (id) DO UPDATE SET label = excluded.label RETURNING id",
        "INSERT INTO entries (id) SELECT $1::bigint RETURNING id",
        "INSERT INTO entries (id) SELECT entry_id FROM source WHERE id = $1 RETURNING id",
        "INSERT INTO entries (id) SELECT entry_id FROM source ORDER BY id LIMIT 1 RETURNING id",
        "INSERT INTO entries (id) SELECT COUNT(*) FROM source RETURNING id",
        "UPDATE ONLY (entries) AS e SET label = 'updated' WHERE $1 = e.id RETURNING id",
        "UPDATE entries SET label = 'updated' WHERE token = $1 AND id > 0 RETURNING id",
        "WITH entries(id) AS (VALUES (1), (1)) UPDATE entries SET label = 'updated'
         WHERE id = $1 RETURNING id",
        "DELETE FROM ONLY entries AS e WHERE e.id IS NOT DISTINCT FROM $1 RETURNING e.id",
        "DELETE FROM entries WHERE label = 'previous' AND sequence IS NOT NULL
         AND sequence = $1 RETURNING id",
    ];
    let unproven = [
        "INSERT INTO entries (id) VALUES (1), (2) RETURNING id",
        "INSERT INTO entries (id) VALUES (generate_series(1, 2)) RETURNING id",
        "INSERT INTO entries (id) SELECT generate_series(1, 2) RETURNING id",
        "INSERT INTO entries (id) SELECT entry_id FROM source RETURNING id",
        "WITH source(id, entry_id) AS (VALUES (1, 10), (1, 20))
         INSERT INTO entries (id) SELECT entry_id FROM source WHERE id = 1 RETURNING id",
        "UPDATE entries SET label = 'updated' WHERE id = $1::double precision RETURNING id",
        "UPDATE entries SET label = 'updated' WHERE id = $1 OR id = $2 RETURNING id",
        "UPDATE entries SET label = 'updated' WHERE entries.id = entries.sequence RETURNING id",
        "UPDATE entries AS e SET label = 'updated' FROM source s WHERE e.id = s.entry_id RETURNING e.id",
        "DELETE FROM entries USING source WHERE entries.id = source.entry_id RETURNING entries.id",
        "DELETE FROM entries WHERE token IS NOT DISTINCT FROM $1 RETURNING id",
        "DELETE FROM entries WHERE id = $1 RETURNING $01::double precision AS key",
        "DELETE FROM entries WHERE label = $1 RETURNING id",
        "DELETE FROM entries WHERE sequence = $1 RETURNING id",
        "DELETE FROM entries",
    ];
    for (statements, expected) in [
        (&by_key[..], RowBound::AtMostOne),
        (&unproven[..], RowBound::Unknown),
    ] {
        for &sql in statements {
            let description = postgres::describe_query(&schema, sql, &QueryTypeOptions::default())
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
            assert_eq!(description.row_bound, expected, "{sql}");
        }
    }
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_proves_non_null_coalesce_and_count() {
    let schema = schema();
    let options = QueryTypeOptions::default();
    let describe = |sql: &str| {
        postgres::describe_query(&schema, sql, &options)
            .unwrap_or_else(|error| panic!("{sql}: {error}"))
    };
    for (expression, nullable) in [
        ("COALESCE(e.detail, '')", false),
        ("COALESCE(e.score, e.id)", false),
        ("COALESCE(e.score, (0::smallint))", false),
        ("COALESCE(e.detail, COALESCE(NULL, 'missing'))", false),
        ("COALESCE(e.detail, $1)", true),
        ("COALESCE(e.score, NULL::smallint)", true),
        ("(SELECT COUNT(*) FROM query_event WHERE false)", false),
        ("(SELECT pg_catalog.count(*) FROM query_event)", false),
        ("(SELECT COUNT(*) FROM query_event GROUP BY score)", true),
        ("(SELECT COUNT(*) FROM query_event HAVING false)", true),
        ("(SELECT COUNT(*) FROM query_event OFFSET 1)", true),
        ("(SELECT COUNT(*) FROM query_event LIMIT 0)", true),
        (
            "(SELECT COUNT(*) OVER () FROM query_event WHERE false)",
            true,
        ),
        (
            "(SELECT COUNT(*) FILTER (WHERE e.id = 1) FROM query_event)",
            true,
        ),
        ("(SELECT SUM(score) FROM query_event WHERE false)", true),
    ] {
        let sql = format!("SELECT {expression} AS value FROM query_event e");
        assert_eq!(describe(&sql).columns[0].nullable, nullable, "{sql}");
    }
    assert_eq!(
        describe("SELECT COUNT(*) AS total FROM query_event").row_bound,
        RowBound::AtMostOne
    );
    assert_eq!(
        describe("SELECT COUNT(*) AS total FROM query_event GROUP BY score").row_bound,
        RowBound::Unknown
    );
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_describes_commands_and_checks_their_bindings() {
    let schema = schema();
    let options = QueryTypeOptions::default();
    for (sql, expected) in [
        (
            "INSERT INTO query_event (id, detail) VALUES ($1, $2) ON CONFLICT (id) DO NOTHING",
            [("$1".into(), BIG), ("$2".into(), ColumnType::Text)].into(),
        ),
        (
            "WITH matching AS (SELECT id FROM query_account WHERE label = $2)
             UPDATE query_event AS event SET score = $1 FROM matching WHERE matching.id = event.id",
            [("$1".into(), SMALL), ("$2".into(), ColumnType::Text)].into(),
        ),
        (
            "DELETE FROM query_event AS event USING query_account AS account
             WHERE event.id = account.id AND event.id = $1",
            [("$1".into(), BIG)].into(),
        ),
    ] {
        let description = postgres::describe_query(&schema, sql, &options)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert!(!description.returns_rows);
        assert!(description.columns.is_empty());
        assert_eq!(description.parameter_types, expected);
        assert!(matches!(
            postgres::infer_columns(&schema, sql),
            Err(QueryTypeError::Unsupported { feature }) if feature == "statement without RETURNING"
        ));
    }

    let rows = postgres::describe_query(&schema, "SELECT FROM query_event", &options).unwrap();
    assert!(rows.returns_rows);
    assert!(rows.columns.is_empty());
    let rows = postgres::describe_query(
        &schema,
        "WITH removed AS (DELETE FROM query_event WHERE id = $1) SELECT 1 AS confirmed",
        &options,
    )
    .unwrap();
    assert!(rows.returns_rows);
    assert_eq!(rows.parameter_types, [("$1".into(), BIG)].into());
    assert!(matches!(
        postgres::describe_query(
            &schema,
            "WITH removed AS (DELETE FROM query_event) SELECT * FROM removed",
            &options,
        ),
        Err(QueryTypeError::Unsupported { .. })
    ));
    assert!(matches!(
        postgres::describe_query(&schema, "UPDATE query_event SET missing = $1", &options),
        Err(QueryTypeError::UnknownColumn { .. })
    ));
    assert!(matches!(
        postgres::describe_query(&schema, "DELETE FROM query_event WHERE $1 IS NULL", &options),
        Err(QueryTypeError::UnresolvedParameter { name }) if name == "$1"
    ));
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_proves_single_rows_from_complete_keys() {
    let schema = Schema::parse(
        "CREATE TABLE accounts (id bigint PRIMARY KEY, ref bigint, email text UNIQUE);
         CREATE TABLE memberships (
             account_id bigint,
             region varchar(10),
             badge uuid,
             serial smallint NOT NULL UNIQUE,
             UNIQUE (account_id, region)
         );
         CREATE UNIQUE INDEX membership_badge ON memberships (badge DESC);",
        Dialect::Postgres,
    )
    .unwrap();
    for sql in [
        "SELECT * FROM accounts WHERE id = $1",
        "SELECT (a.id + 1) AS next_id FROM accounts AS a WHERE $1 = (a.id)",
        "SELECT a.* FROM accounts AS a (key, id) WHERE a.key = 1",
        "SELECT id FROM ONLY (accounts) WHERE public.accounts.id = -1",
        "SELECT id FROM accounts WHERE id = $1 AND (ref IN (1, 2) OR email IS NULL)",
        "SELECT id FROM accounts WHERE email = $1::text ORDER BY id",
        "SELECT id FROM accounts WHERE email = 'one@example.test'",
        "SELECT account_id FROM memberships WHERE account_id = 7 AND ($1 = memberships.region)",
        "SELECT badge FROM memberships WHERE badge = UUID '66edc57b-c13a-4fd4-bfab-72b7af433343'",
        "SELECT serial FROM memberships WHERE serial IS NOT DISTINCT FROM $1",
    ] {
        let description = postgres::describe_query(&schema, sql, &QueryTypeOptions::default())
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(description.row_bound, RowBound::AtMostOne, "{sql}");
    }

    for sql in [
        "SELECT id FROM accounts WHERE id = $1 OR id = $2",
        "SELECT id FROM accounts WHERE (id = $1 AND ref = 1) OR ref = 2",
        "SELECT id FROM accounts WHERE id = ref",
        "SELECT id FROM accounts AS a (key, id) WHERE a.id = 1",
        "SELECT id FROM accounts WHERE id::text = $1",
        "SELECT id FROM accounts WHERE id = $1::double precision",
        "SELECT $01::double precision AS input FROM accounts WHERE id = $1",
        "SELECT id FROM accounts TABLESAMPLE SYSTEM ($1) WHERE id = $1",
        "SELECT (SELECT count(*) FROM accounts TABLESAMPLE SYSTEM ($1)) AS sampled FROM accounts WHERE id = $1",
        "SELECT id FROM accounts WHERE email IS NOT DISTINCT FROM $1",
        "SELECT id FROM accounts WHERE email COLLATE \"case_insensitive\" = $1",
        "SELECT id FROM accounts WHERE email = 'fixed' COLLATE \"case_insensitive\"",
        "SELECT account_id FROM memberships WHERE account_id = 7",
        "SELECT account_id FROM memberships WHERE account_id = 7 AND (region = 'a' OR region = 'b')",
        "SELECT a.id FROM accounts AS a JOIN memberships AS m ON m.account_id = a.id WHERE a.id = 1",
        "WITH accounts(id) AS (VALUES (1), (1)) SELECT id FROM accounts WHERE id = 1",
        "SELECT generate_series(1, 5)::bigint AS generated FROM accounts WHERE id = 1",
        "SELECT id FROM accounts WHERE id = 1 ORDER BY generate_series(1, 5)",
        "SELECT id FROM accounts WHERE id = 1 GROUP BY GROUPING SETS ((id), (id))",
        "SELECT id FROM accounts WHERE id = 1 UNION ALL SELECT id FROM accounts WHERE id = 1",
    ] {
        let description = postgres::describe_query(&schema, sql, &QueryTypeOptions::default())
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(description.row_bound, RowBound::Unknown, "{sql}");
    }

    let options = QueryTypeOptions {
        parameter_types: [("$1".into(), ColumnType::Double)].into(),
        ..QueryTypeOptions::default()
    };
    let description =
        postgres::describe_query(&schema, "SELECT id FROM accounts WHERE id = $1", &options)
            .unwrap();
    assert_eq!(description.row_bound, RowBound::Unknown);
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_lock_strengths_preserve_query_analysis() {
    let schema = schema();
    let options = QueryTypeOptions::default();
    for sql in [
        "SELECT id FROM query_account WHERE id = $1 FOR NO KEY UPDATE",
        "SELECT a.id FROM query_account AS a WHERE a.id = $1
         fOr nO /* same lock order */ kEy UPdATE OF a NOWAIT",
        "SELECT a.id FROM query_account AS a WHERE a.id = $1
         FOR KEY -- retain line locations
         SHARE OF a SKIP LOCKED",
        "SELECT a.id FROM query_account AS a WHERE a.id = $1
         FOR KEY SHARE OF a FOR NO KEY UPDATE OF a",
    ] {
        let description = postgres::describe_query(&schema, sql, &options)
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(description.row_bound, RowBound::AtMostOne, "{sql}");
        assert_eq!(description.parameter_types["$1"], BIG, "{sql}");
        assert!(!description.columns[0].nullable, "{sql}");
        assert_columns(
            &postgres::infer_columns(&schema, sql).unwrap(),
            &[("id", BIG)],
        );
    }

    let unbounded = postgres::describe_query(
        &schema,
        "SELECT id FROM query_account FOR KEY SHARE",
        &options,
    )
    .unwrap();
    assert_eq!(unbounded.row_bound, RowBound::Unknown);
    assert!(matches!(
        postgres::describe_query(
            &schema,
            "WITH locked AS (SELECT id FROM query_account WHERE id = $1 FOR NO KEY UPDATE)
             SELECT id + $2 FROM locked",
            &options,
        ),
        Err(QueryTypeError::MissingColumnAlias { span: Some(span), .. }) if span.start_line == 2
    ));
    assert!(matches!(
        postgres::infer_columns(&schema, "SELECT id FROM query_account FOR \"KEY\" SHARE"),
        Err(QueryTypeError::Parse(_))
    ));
    let expression = "SELECT SUBSTRING(label FROM 1 FOR key share) AS fragment
                      FROM query_account AS a (label, share)";
    assert!(matches!(
        postgres::infer_columns(&schema, expression),
        Err(QueryTypeError::Parse(_))
    ));
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_proves_key_preserving_joins() {
    let schema = Schema::parse(
        "CREATE TABLE account (id bigint PRIMARY KEY, backup_id bigint);
         CREATE TABLE profile (
            user_id bigint PRIMARY KEY REFERENCES account(id),
            country_code text NOT NULL,
            row_number integer,
            UNIQUE (country_code, row_number)
         );
         CREATE TABLE region (country_code text, row_number integer,
            UNIQUE (country_code, row_number));
         CREATE TABLE comment (account_id bigint REFERENCES account(id));
         CREATE TABLE measurement (precise_id bigint UNIQUE, approximate_id double precision UNIQUE);",
        Dialect::Postgres,
    )
    .unwrap();
    let options = QueryTypeOptions::default();
    let by_key = [
        "SELECT a.id FROM account a JOIN profile p ON p.user_id = a.id WHERE a.id = $1",
        "SELECT a.id FROM account a JOIN profile p ON p.user_id = a.id WHERE p.user_id = $1",
        "SELECT a.id FROM account a JOIN profile p ON p.user_id = a.id AND p.user_id = $1",
        "SELECT a.id FROM account a JOIN profile p ON TRUE WHERE p.user_id = $1 AND p.user_id = a.id",
        "SELECT a.id FROM account a LEFT JOIN profile p ON a.id = p.user_id WHERE a.id = $1",
        "SELECT a.id FROM account a LEFT JOIN profile p ON p.user_id IS NOT DISTINCT FROM a.backup_id WHERE a.id = $1",
        "SELECT a.id FROM account a LEFT JOIN profile p ON p.user_id = $2 WHERE a.id = $1",
        "SELECT a.id FROM account a LEFT JOIN profile p ON p.user_id = a.id
            LEFT JOIN region r ON r.country_code = p.country_code AND r.row_number = p.row_number WHERE a.id = $1",
        "SELECT a.id FROM account a JOIN profile p ON p.user_id = a.id
            JOIN region r ON r.country_code = p.country_code AND r.row_number = p.row_number
            WHERE r.country_code = 'CA' AND r.row_number = 1",
        "SELECT a.id FROM account a JOIN profile p ON p.user_id = a.id
            LEFT JOIN region r ON r.country_code = p.country_code AND r.row_number = p.row_number WHERE p.user_id = $1",
        "SELECT a.id FROM account a JOIN account b (key, spare) ON b.key = a.backup_id WHERE a.id = $1",
        "SELECT m.approximate_id FROM account a JOIN measurement m ON m.approximate_id = a.id WHERE a.id = $1",
    ];
    let unproven = [
        "SELECT a.id FROM account a JOIN profile p ON p.user_id = a.id",
        "SELECT a.id FROM account a LEFT JOIN profile p ON p.user_id = a.id AND a.id = $1",
        "SELECT a.id FROM account a LEFT JOIN profile p ON p.user_id = a.id WHERE p.user_id = $1",
        "SELECT a.id FROM account a LEFT JOIN profile p ON TRUE WHERE a.id = p.user_id",
        "SELECT a.id FROM account a LEFT JOIN profile p ON p.user_id = a.id OR p.user_id = a.backup_id WHERE a.id = $1",
        "SELECT a.id FROM account a JOIN comment c ON c.account_id = a.id WHERE a.id = $1",
        "SELECT p.user_id FROM profile p LEFT JOIN region r ON r.country_code = p.country_code WHERE p.user_id = $1",
        "SELECT p.user_id FROM profile p LEFT JOIN region r
            ON r.country_code = p.country_code AND r.row_number IS NOT DISTINCT FROM p.row_number
            WHERE p.user_id = $1",
        "SELECT a.id FROM account a LEFT JOIN account b (key, spare) ON b.spare = a.id WHERE a.id = $1",
        "SELECT m.precise_id FROM measurement m JOIN account a ON m.precise_id = a.id::double precision WHERE a.id = $1",
        "SELECT a.id FROM account a JOIN profile p ON a.id::text = p.user_id::text WHERE a.id = $1",
        "SELECT a.id FROM account a FULL JOIN profile p ON p.user_id = a.id WHERE a.id = $1",
    ];
    for (queries, expected) in [
        (&by_key[..], RowBound::AtMostOne),
        (&unproven[..], RowBound::Unknown),
    ] {
        for &sql in queries {
            let description = postgres::describe_query(&schema, sql, &options)
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
            assert_eq!(description.row_bound, expected, "{sql}");
        }
    }
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_resolves_key_table_through_search_path() {
    let schema = Schema::parse(
        "CREATE TABLE accounts (id bigint PRIMARY KEY);
         CREATE SCHEMA inventory;
         CREATE TABLE inventory.accounts (id bigint);",
        Dialect::Postgres,
    )
    .unwrap();
    let options = QueryTypeOptions {
        search_path: vec!["inventory".into(), "public".into()],
        ..QueryTypeOptions::default()
    };
    for (table, expected) in [
        ("accounts", RowBound::Unknown),
        ("public.accounts", RowBound::AtMostOne),
    ] {
        let sql = format!("SELECT id FROM {table} WHERE id = $1");
        assert_eq!(
            postgres::describe_query(&schema, &sql, &options)
                .unwrap()
                .row_bound,
            expected
        );
    }
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_proves_constant_limits_without_ties() {
    let schema = schema();
    for (suffix, expected) in [
        ("LIMIT 0", RowBound::AtMostOne),
        ("LIMIT (1) OFFSET 10", RowBound::AtMostOne),
        ("OFFSET 2 ROWS FETCH FIRST ROW ONLY", RowBound::AtMostOne),
        ("FETCH FIRST 1 ROW ONLY", RowBound::AtMostOne),
        ("LIMIT $1", RowBound::Unknown),
        ("LIMIT 2", RowBound::Unknown),
        ("FETCH FIRST 1 ROW WITH TIES", RowBound::Unknown),
    ] {
        let sql = format!("SELECT balance FROM query_account ORDER BY balance {suffix}");
        let description = postgres::describe_query(&schema, &sql, &QueryTypeOptions::default())
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(description.row_bound, expected, "{sql}");
    }
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_carries_nullability_through_outer_join_keys_and_ctes() {
    let schema = schema();
    for (join, nullable) in [
        ("LEFT", [false, false, true, true]),
        ("RIGHT", [false, true, false, true]),
        ("FULL", [false, true, true, true]),
    ] {
        let sql = format!(
            "WITH joined AS (
                 SELECT id AS merged_id, a.id AS account_id, e.id AS event_id, id AS optional_id
                 FROM query_account AS a {join} JOIN query_event AS e USING (id)
             ), combined AS (
                 SELECT * FROM joined
                 UNION ALL
                 SELECT id, id, id, NULL FROM query_account
             )
             SELECT combined.* FROM combined"
        );
        let description =
            postgres::describe_query(&schema, &sql, &QueryTypeOptions::default()).unwrap();
        assert_eq!(
            description
                .columns
                .iter()
                .map(|column| column.nullable)
                .collect::<Vec<_>>(),
            nullable,
            "{join} JOIN",
        );
    }
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_is_conservative_for_grouping_sets_and_recursion() {
    let schema = schema();
    let options = QueryTypeOptions::default();
    let grouped = postgres::describe_query(
        &schema,
        "SELECT id FROM query_account GROUP BY ROLLUP(id)",
        &options,
    )
    .unwrap();
    assert!(grouped.columns[0].nullable);

    let recursive = postgres::describe_query(
        &schema,
        "
        WITH RECURSIVE chain(a, b) AS (
            SELECT 1 AS a, 2 AS b
            UNION ALL
            SELECT b AS a, NULL AS b FROM chain WHERE a < 10
        )
        SELECT * FROM chain
        ",
        &options,
    )
    .unwrap();
    assert!(recursive.columns.iter().all(|column| column.nullable));
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_description_collects_placeholders_in_named_window_frames() {
    let options = QueryTypeOptions {
        parameter_types: [("$2".into(), BIG)].into(),
        ..QueryTypeOptions::default()
    };
    let description = postgres::describe_query(
        &schema(),
        "
        SELECT count(*) OVER recent AS total FROM query_account
        WHERE id = $1
        WINDOW recent AS (ORDER BY id ROWS BETWEEN $1 PRECEDING AND $2 FOLLOWING)
        LIMIT $3
        ",
        &options,
    )
    .unwrap();
    assert_eq!(description.parameters, ["$1", "$2", "$3"]);
    assert_eq!(
        description.parameter_types,
        [("$1".into(), BIG), ("$3".into(), BIG)].into(),
    );
    assert_eq!(description.row_bound, RowBound::Unknown);
}

#[test]
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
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
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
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
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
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
#[cfg(all(
    feature = "sqlite",
    any(feature = "postgres", feature = "postgres-offline")
))]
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
#[cfg(all(
    feature = "sqlite",
    any(feature = "postgres", feature = "postgres-offline")
))]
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
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
fn postgres_set_operations_reconcile_branch_types_and_names() {
    let columns = postgres::infer_columns(
        &schema(),
        "SELECT score AS metric FROM query_event UNION ALL SELECT id AS unused FROM query_account",
    )
    .unwrap();
    assert_columns(&columns, &[("metric", BIG)]);
}

#[test]
#[cfg(all(
    feature = "sqlite",
    any(feature = "postgres", feature = "postgres-offline")
))]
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
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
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
#[cfg(all(
    feature = "sqlite",
    any(feature = "postgres", feature = "postgres-offline")
))]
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
#[cfg(all(
    feature = "sqlite",
    any(feature = "postgres", feature = "postgres-offline")
))]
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
#[cfg(all(
    feature = "sqlite",
    any(feature = "postgres", feature = "postgres-offline")
))]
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
#[cfg(all(
    feature = "sqlite",
    any(feature = "postgres", feature = "postgres-offline")
))]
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
#[cfg(any(feature = "postgres", feature = "postgres-offline"))]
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
