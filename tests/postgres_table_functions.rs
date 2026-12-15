#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]

use schema_conform::{
    Dialect, QueryDescription, QueryTypeOptions, RowBound, Schema, postgres,
    schema::{ColumnType, IntegerWidth},
};

const INT: ColumnType = ColumnType::Integer(IntegerWidth::Regular);
const BIG: ColumnType = ColumnType::Integer(IntegerWidth::Big);
const TEXT: ColumnType = ColumnType::Text;
const JSONB: ColumnType = ColumnType::Json { binary: true };

const SOURCE_DDL: &str = "
    CREATE TABLE entries (
        id bigint PRIMARY KEY,
        numbers integer[] NOT NULL,
        document jsonb
    );
";

const ROUTINE_DDL: &str = "
    CREATE SCHEMA srf_fixture;
    CREATE TYPE srf_fixture.pair AS (id bigint, label text);
    CREATE TABLE srf_fixture.entry (id bigint PRIMARY KEY, label text NOT NULL);
    CREATE FUNCTION srf_fixture.lookup(id bigint, label text DEFAULT 'missing')
        RETURNS TABLE (entry_id bigint, entry_label text)
        LANGUAGE sql AS $$ SELECT $1, $2 $$;
    CREATE FUNCTION srf_fixture.lookup(label text)
        RETURNS TABLE (entry_id text, entry_label text)
        LANGUAGE sql AS $$ SELECT $1, $1 $$;
    CREATE FUNCTION srf_fixture.generate_series(integer, integer)
        RETURNS TABLE (label text) LANGUAGE sql AS $$ SELECT 'label'::text $$;
    CREATE FUNCTION srf_fixture.pairs() RETURNS SETOF srf_fixture.pair
        LANGUAGE sql AS $$ SELECT 1::bigint, NULL::text $$;
    CREATE FUNCTION srf_fixture.entries() RETURNS SETOF srf_fixture.entry
        LANGUAGE sql AS $$ SELECT NULL::bigint, NULL::text $$;
    CREATE FUNCTION srf_fixture.with_out(seed integer, OUT answer integer)
        LANGUAGE sql AS $$ SELECT seed $$;
    CREATE FUNCTION srf_fixture.bound(integer) RETURNS SETOF integer
        LANGUAGE sql AS $$ SELECT $1 $$;
    CREATE FUNCTION srf_fixture.bound(text) RETURNS integer
        LANGUAGE sql AS $$ SELECT length($1) $$;
    CREATE FUNCTION srf_fixture.bound() RETURNS TABLE (n integer)
        LANGUAGE sql AS $$ SELECT 1 $$;
    CREATE FUNCTION srf_fixture.anonymous() RETURNS SETOF record
        LANGUAGE sql AS $$ SELECT 1::bigint $$;
";

const MULTI_UNNEST: &str = "
    SELECT u.*
    FROM UNNEST(ARRAY[1, 2], ARRAY['first']::text[])
         WITH ORDINALITY AS u(number, label, position)
";

const MIXED_ROWS_FROM: &str = r#"
    SELECT r.*
    FROM ROWS FROM (
        jsonb_to_recordset('[{"id": 7}]'::jsonb) AS (id bigint),
        generate_series(1, 2)
    ) WITH ORDINALITY AS r(record_id, number, position)
"#;

fn schema() -> Schema {
    Schema::parse(SOURCE_DDL, Dialect::Postgres).unwrap()
}

fn describe(schema: &Schema, sql: &str) -> QueryDescription {
    postgres::describe_query(schema, sql, &QueryTypeOptions::default())
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn assert_columns(description: &QueryDescription, expected: &[(&str, ColumnType, bool)]) {
    assert!(description.returns_rows);
    assert_eq!(description.columns.len(), expected.len(), "{description:?}");
    for (column, (name, column_type, nullable)) in description.columns.iter().zip(expected) {
        assert_eq!(&column.name, name);
        assert_eq!(&column.column_type, column_type, "{name}");
        assert_eq!(&column.nullable, nullable, "{name}");
    }
}

fn assert_rejected(schema: &Schema, sql: &str) {
    let result = postgres::describe_query(schema, sql, &QueryTypeOptions::default());
    assert!(result.is_err(), "{sql}: {result:?}");
}

const INVALID_FUNCTION_CALLS: &[&str] = &[
    "SELECT * FROM generate_series(1, generate_series(1, 2))",
    "SELECT * FROM unnest(ARRAY[generate_series(1, 2)])",
    "SELECT * FROM ROWS FROM (generate_series(1, abs(generate_series(1, 2))))",
    "SELECT * FROM generate_series(1, max(2))",
    "SELECT * FROM coalesce(generate_series(1, 2), 1)",
    "SELECT * FROM generate_series(1, (row_number() OVER ())::int)",
    "SELECT * FROM generate_series(1, srf_fixture.bound(2))",
    "SELECT * FROM generate_series(1, srf_fixture.bound())",
    "SELECT * FROM generate_series(1, 2) AS g WHERE generate_series(1, 2) = 1",
    "SELECT * FROM generate_series(1, 2) AS g JOIN unnest(ARRAY[1]) u ON srf_fixture.bound(1) = 1",
];

#[test]
fn checks_table_arguments_at_the_current_query_level_after_overload_resolution() {
    let schema = Schema::parse_postgres_for_queries(ROUTINE_DDL, &[], &[]).unwrap();
    for sql in INVALID_FUNCTION_CALLS {
        assert_rejected(&schema, sql);
    }
    for sql in [
        "SELECT * FROM generate_series(1, (SELECT max(2) AS n))",
        "SELECT * FROM generate_series(1, abs(-2))",
        "SELECT * FROM generate_series(1, 2) WHERE (SELECT max(1) AS n) = 1",
        "SELECT * FROM generate_series(1, srf_fixture.bound('a'::text))",
        "SELECT * FROM generate_series(1, (SELECT srf_fixture.bound(2) AS n))",
    ] {
        assert_columns(&describe(&schema, sql), &[("generate_series", INT, true)]);
    }
}

#[test]
fn resolves_conditional_expressions_in_from() {
    let schema = schema();
    let sql = "SELECT * FROM ROWS FROM (
        coalesce(NULL, 1), greatest(1, 2), least(NULL, 2), nullif(4, 1)
    )";
    assert_columns(
        &describe(&schema, sql),
        &[
            ("coalesce", INT, true),
            ("greatest", INT, true),
            ("least", INT, true),
            ("nullif", INT, true),
        ],
    );
    assert_columns(
        &describe(&schema, "SELECT * FROM coalesce(NULL, 1) AS c"),
        &[("c", INT, true)],
    );
    assert_rejected(&schema, "SELECT * FROM pg_catalog.coalesce(NULL, 1)");
}

#[test]
fn bounds_nesting_across_rows_from_members() {
    let schema = schema();
    let sql = (0..51).fold("SELECT 1".to_owned(), |query, _| {
        format!("SELECT * FROM ROWS FROM (generate_series(1, ({query})))")
    });
    assert!(matches!(
        postgres::describe_query(&schema, &sql, &QueryTypeOptions::default()),
        Err(schema_conform::QueryTypeError::Parse(
            sqlparser::parser::ParserError::RecursionLimitExceeded
        )),
    ));
}

#[test]
fn resolves_scalar_table_function_aliases_and_overloads() {
    let schema = schema();
    let description = describe(
        &schema,
        "SELECT generate_series.* FROM pg_catalog.generate_series($1, 3::bigint)",
    );
    assert_columns(&description, &[("generate_series", BIG, true)]);
    assert_eq!(description.parameters, ["$1"]);
    assert_eq!(description.parameter_types["$1"], BIG);

    let description = describe(
        &schema,
        "SELECT g.g, g.ordinality FROM generate_series(1, 3) WITH ORDINALITY AS g",
    );
    assert_columns(
        &description,
        &[("g", INT, true), ("ordinality", BIG, false)],
    );
    assert_rejected(
        &schema,
        "SELECT generate_series.* FROM generate_series(1, 3) AS g",
    );
    assert_rejected(&schema, "SELECT * FROM generate_series('miss', true)");
}

#[test]
fn tracks_column_order_and_nullability_for_unnest() {
    let schema = schema();
    let description = describe(
        &schema,
        "SELECT * FROM pg_catalog.unnest($1::bigint[]) AS u(value)",
    );
    assert_columns(&description, &[("value", BIG, true)]);
    assert_eq!(
        description.parameter_types["$1"],
        ColumnType::Array(Box::new(BIG))
    );

    let description = describe(&schema, MULTI_UNNEST);
    assert_columns(
        &description,
        &[
            ("number", INT, true),
            ("label", TEXT, true),
            ("position", BIG, false),
        ],
    );
    for sql in [
        "SELECT * FROM unnest(ARRAY[1], ARRAY[true])",
        r#"SELECT * FROM "unnest"(ARRAY[1], ARRAY[true])"#,
    ] {
        assert_columns(
            &describe(&schema, sql),
            &[("unnest", INT, true), ("unnest", ColumnType::Boolean, true)],
        );
    }
    assert_rejected(
        &schema,
        "SELECT * FROM pg_catalog.unnest(ARRAY[1], ARRAY[true])",
    );
}

#[test]
fn resolves_lateral_inputs_and_extends_outer_join_columns_with_nulls() {
    let schema = schema();
    for from in [
        "entries AS e, unnest(e.numbers) WITH ORDINALITY AS u(number, position)",
        "entries AS e CROSS JOIN unnest(e.numbers) WITH ORDINALITY AS u(number, position)",
        "entries AS e CROSS JOIN LATERAL unnest(e.numbers) WITH ORDINALITY AS u(number, position)",
        "entries AS e CROSS JOIN LATERAL generate_series(1, e.numbers[1]) WITH ORDINALITY AS u(number, position)",
    ] {
        let description = describe(&schema, &format!("SELECT e.id, u.* FROM {from}"));
        assert_columns(
            &description,
            &[
                ("id", BIG, false),
                ("number", INT, true),
                ("position", BIG, false),
            ],
        );
    }

    let description = describe(
        &schema,
        "SELECT e.id, u.* FROM entries AS e
         LEFT JOIN LATERAL unnest(e.numbers) WITH ORDINALITY AS u(number, position) ON true",
    );
    assert_columns(
        &description,
        &[
            ("id", BIG, false),
            ("number", INT, true),
            ("position", BIG, true),
        ],
    );

    let description = describe(
        &schema,
        "SELECT u.number FROM entries AS prior, entries AS e
         RIGHT JOIN unnest(prior.numbers) AS u(number) ON true",
    );
    assert_columns(&description, &[("number", INT, true)]);

    for sql in [
        "SELECT * FROM unnest(e.numbers) AS u, entries AS e",
        "SELECT * FROM entries AS e RIGHT JOIN unnest(e.numbers) AS u ON true",
        "SELECT * FROM entries AS e FULL JOIN LATERAL unnest(e.numbers) AS u ON true",
        "SELECT * FROM entries AS e, (SELECT * FROM unnest(e.numbers)) AS u",
        "SELECT * FROM ROWS FROM (unnest(ARRAY[1]), generate_series(1, unnest))",
        "SELECT e.id FROM entries AS e WHERE EXISTS (
             SELECT 1 FROM entries AS e RIGHT JOIN unnest(e.numbers) AS u ON true
         )",
    ] {
        assert_rejected(&schema, sql);
    }
}

#[test]
fn function_sources_do_not_inherit_the_bound_of_a_unique_input_row() {
    let schema = schema();
    let sql = "SELECT u.* FROM entries AS e, unnest(e.numbers) AS u(number) WHERE e.id = $1";
    let description = describe(&schema, sql);
    assert_eq!(description.parameter_types["$1"], BIG);
    assert_eq!(description.row_bound, RowBound::Unknown);
    assert_eq!(
        describe(&schema, &format!("{sql} LIMIT 1")).row_bound,
        RowBound::AtMostOne
    );
}

#[test]
fn distinguishes_known_out_columns_from_anonymous_records() {
    let schema = schema();
    let description = describe(&schema, "SELECT j.* FROM jsonb_each($1) AS j(k)");
    assert_columns(&description, &[("k", TEXT, true), ("value", JSONB, true)]);
    assert_eq!(description.parameter_types["$1"], JSONB);

    let description = describe(
        &schema,
        "SELECT j.value FROM jsonb_array_elements_text('[]'::jsonb) AS j",
    );
    assert_columns(&description, &[("value", TEXT, true)]);

    for sql in [
        "SELECT r.* FROM jsonb_to_recordset($1) AS r(id bigint, label text)",
        "SELECT * FROM jsonb_to_recordset($1) AS (id bigint, label text)",
    ] {
        let description = describe(&schema, sql);
        assert_columns(&description, &[("id", BIG, true), ("label", TEXT, true)]);
        assert_eq!(description.parameter_types["$1"], JSONB);
    }
    let description = describe(
        &schema,
        "SELECT * FROM jsonb_to_record('{}'::jsonb) AS r(id bigint)",
    );
    assert_columns(&description, &[("id", BIG, true)]);

    for sql in [
        "SELECT * FROM jsonb_to_recordset('[]'::jsonb)",
        "SELECT * FROM jsonb_to_recordset('[]'::jsonb) AS r(id)",
        "SELECT * FROM jsonb_to_recordset('[]'::jsonb) AS r(id bigint, id text)",
        "SELECT * FROM jsonb_to_recordset('[]'::jsonb) WITH ORDINALITY AS r(id bigint)",
        "SELECT * FROM jsonb_each('{}'::jsonb) AS r(key text, value jsonb)",
        "SELECT * FROM generate_series(1, 2) AS r(id integer)",
        "SELECT * FROM generate_series(1, 2) AS r(id, extra)",
    ] {
        assert_rejected(&schema, sql);
    }
}

#[test]
fn combines_parallel_table_functions_in_rows_from() {
    let schema = schema();
    let description = describe(&schema, MIXED_ROWS_FROM);
    assert_columns(
        &description,
        &[
            ("record_id", BIG, true),
            ("number", INT, true),
            ("position", BIG, false),
        ],
    );
    let inferred = postgres::infer_columns(&schema, MIXED_ROWS_FROM).unwrap();
    assert!(
        inferred
            .iter()
            .map(|column| (&column.name, &column.column_type))
            .eq(description
                .columns
                .iter()
                .map(|column| (&column.name, &column.column_type)))
    );
    let description = describe(
        &schema,
        "SELECT * FROM ROWS FROM (
             jsonb_to_record($1) AS (id bigint), generate_series(1, $2::bigint)
         ) WITH ORDINALITY",
    );
    assert_eq!(description.parameters, ["$1", "$2"]);
    assert_eq!(description.parameter_types["$1"], JSONB);
    assert_eq!(description.parameter_types["$2"], BIG);

    for (sql, columns) in [
        (
            "SELECT r.* FROM ROWS FROM (generate_series(1, 2)) AS r",
            &[("r", INT, true)][..],
        ),
        (
            "SELECT r.* FROM ROWS FROM (generate_series(1, 2), unnest(ARRAY[true])) AS r",
            &[
                ("generate_series", INT, true),
                ("unnest", ColumnType::Boolean, true),
            ],
        ),
        (
            "SELECT jsonb_to_record.* FROM ROWS FROM (
                 jsonb_to_record('{}'::jsonb) AS (id bigint), generate_series(1, 2)
             )",
            &[("id", BIG, true), ("generate_series", INT, true)],
        ),
        (
            "SELECT * FROM ROWS FROM (jsonb_to_record('{}'::jsonb)) AS r(id bigint)",
            &[("id", BIG, true)],
        ),
        (
            "SELECT r.* FROM entries AS e CROSS JOIN LATERAL ROWS FROM (
                 unnest(e.numbers), jsonb_each(e.document)
             ) AS r(number, k, v)",
            &[("number", INT, true), ("k", TEXT, true), ("v", JSONB, true)],
        ),
    ] {
        assert_columns(&describe(&schema, sql), columns);
    }

    assert_rejected(
        &schema,
        "SELECT * FROM ROWS FROM (
             jsonb_to_record('{}'::jsonb), generate_series(1, 2)
         ) AS r(id bigint)",
    );

    let description = describe(
        &schema,
        "DELETE FROM entries AS e
         USING ROWS FROM (generate_series(1::bigint, $1)) WITH ORDINALITY AS r(id, position)
         WHERE e.id = r.id
         RETURNING r.position",
    );
    assert_columns(&description, &[("position", BIG, false)]);
    assert_eq!(description.parameter_types["$1"], BIG);
}

#[test]
fn uses_the_selected_declaration_to_describe_user_functions() {
    let schema = Schema::parse_postgres_for_queries(ROUTINE_DDL, &[], &[]).unwrap();
    let description = describe(&schema, "SELECT * FROM srf_fixture.lookup(id => $1)");
    assert_columns(
        &description,
        &[("entry_id", BIG, true), ("entry_label", TEXT, true)],
    );
    assert_eq!(description.parameter_types["$1"], BIG);

    let options = QueryTypeOptions {
        search_path: vec!["srf_fixture".into()],
        ..QueryTypeOptions::default()
    };
    let description =
        postgres::describe_query(&schema, "SELECT * FROM lookup('label')", &options).unwrap();
    assert_columns(
        &description,
        &[("entry_id", TEXT, true), ("entry_label", TEXT, true)],
    );
    assert_eq!(description.row_bound, RowBound::Unknown);

    let sql = "SELECT * FROM generate_series(1, 2) AS r";
    assert_columns(
        &postgres::describe_query(&schema, sql, &options).unwrap(),
        &[("r", INT, true)],
    );
    let explicit_path = QueryTypeOptions {
        search_path: vec!["srf_fixture".into(), "pg_catalog".into()],
        ..QueryTypeOptions::default()
    };
    assert_columns(
        &postgres::describe_query(&schema, sql, &explicit_path).unwrap(),
        &[("label", TEXT, true)],
    );

    for sql in [
        "SELECT p.* FROM srf_fixture.pairs() AS p",
        "SELECT p.* FROM srf_fixture.entries() AS p",
    ] {
        assert_columns(
            &describe(&schema, sql),
            &[("id", BIG, true), ("label", TEXT, true)],
        );
    }
    assert_columns(
        &describe(&schema, "SELECT p.answer FROM srf_fixture.with_out(1) AS p"),
        &[("answer", INT, true)],
    );
    assert_columns(
        &describe(
            &schema,
            "SELECT * FROM srf_fixture.anonymous() AS r(id bigint)",
        ),
        &[("id", BIG, true)],
    );
    assert_rejected(&schema, "SELECT * FROM srf_fixture.anonymous()");
    assert_rejected(
        &schema,
        "SELECT * FROM srf_fixture.pairs() AS p(id bigint, label text)",
    );
    assert_rejected(
        &schema,
        "SELECT * FROM srf_fixture.lookup(1) AS p(entry_id bigint, entry_label text)",
    );
}

#[cfg(feature = "postgres-offline")]
#[test]
fn older_snapshots_can_still_describe_builtin_table_functions() {
    let snapshot = r#"{"version":1,"namespaces":["public"],"types":[],"relations":[]}"#;
    let schema = Schema::from_postgres_catalog(snapshot).unwrap();
    assert_columns(
        &describe(&schema, "SELECT * FROM pg_catalog.generate_series(1, 2)"),
        &[("generate_series", INT, true)],
    );
}

#[cfg(feature = "postgres")]
#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn postgres_pads_and_numbers_parallel_function_results() {
    use ::postgres::{Client, NoTls};

    let url = std::env::var("SCHEMA_CONFORM_TEST_DATABASE_URL").unwrap();
    let mut client = Client::connect(&url, NoTls).unwrap();
    let rows = client
        .query(&format!("{MULTI_UNNEST} ORDER BY position"), &[])
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<_, Option<&str>>("label"), Some("first"));
    assert_eq!(rows[1].get::<_, Option<&str>>("label"), None);
    assert_eq!(rows[1].get::<_, i32>("number"), 2);
    assert_eq!(rows[1].get::<_, i64>("position"), 2);

    let rows = client
        .query(&format!("{MIXED_ROWS_FROM} ORDER BY position"), &[])
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].get::<_, Option<i64>>("record_id"), Some(7));
    assert_eq!(rows[1].get::<_, Option<i64>>("record_id"), None);
    assert_eq!(rows[1].get::<_, i64>("position"), 2);
}

#[cfg(feature = "postgres-catalog")]
#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn exported_and_declared_routines_match_postgres() {
    use ::postgres::{Client, NoTls, Statement};

    let url = std::env::var("SCHEMA_CONFORM_TEST_DATABASE_URL").unwrap();
    let mut client = Client::connect(&url, NoTls).unwrap();
    let namespace = format!("sc_srf_{}", std::process::id());
    let ddl = ROUTINE_DDL.replace("srf_fixture", &namespace);
    let declared = Schema::parse_postgres_for_queries(&ddl, &[], &[]).unwrap();
    let queries = [
        format!("SELECT * FROM {namespace}.lookup(id => $1)"),
        format!("SELECT * FROM {namespace}.lookup('label')"),
        format!("SELECT * FROM {namespace}.pairs() WITH ORDINALITY"),
        format!("SELECT * FROM {namespace}.entries()"),
        format!("SELECT * FROM {namespace}.with_out(1) AS r"),
        format!("SELECT * FROM {namespace}.anonymous() AS r(id bigint)"),
        format!("SELECT * FROM {namespace}.generate_series(1, 2) AS r"),
        format!("SELECT * FROM generate_series(1, {namespace}.bound('abc'::text))"),
        "SELECT * FROM generate_series(1, (SELECT max(2) AS n))".into(),
    ];

    client.batch_execute(&ddl).unwrap();
    let snapshot = postgres::export_query_catalog(&mut client, &[&namespace]);
    let statements: Result<Vec<Statement>, _> =
        queries.iter().map(|sql| client.prepare(sql)).collect();
    let rejected = INVALID_FUNCTION_CALLS
        .iter()
        .map(|sql| {
            let sql = sql.replace("srf_fixture", &namespace);
            let rejected = client.prepare(&sql).is_err();
            (sql, rejected)
        })
        .collect::<Vec<_>>();
    let null_row = client.query_one(&queries[3], &[]);
    client
        .batch_execute(&format!("DROP SCHEMA {namespace} CASCADE"))
        .unwrap();

    let snapshot = snapshot.unwrap();
    let json: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    assert_eq!(json["version"], 2);
    let imported = Schema::from_postgres_catalog(&snapshot).unwrap();
    for (sql, pg_rejected) in rejected {
        assert!(pg_rejected, "{sql}");
        assert_rejected(&declared, &sql);
        assert_rejected(&imported, &sql);
    }
    for (sql, statement) in queries.iter().zip(statements.unwrap()) {
        let description = describe(&declared, sql);
        assert_eq!(description, describe(&imported, sql), "{sql}");
        assert_eq!(
            description.columns.len(),
            statement.columns().len(),
            "{sql}"
        );
        for (column, live) in description.columns.iter().zip(statement.columns()) {
            assert_eq!(column.name, live.name(), "{sql}");
            assert_eq!(
                Some(&column.column_type),
                ColumnType::parse_postgres_builtin(live.type_().name()).as_ref(),
                "{sql}",
            );
        }
        assert_eq!(description.parameter_types.len(), statement.params().len());
        for (index, live) in statement.params().iter().enumerate() {
            assert_eq!(
                description.parameter_types.get(&format!("${}", index + 1)),
                ColumnType::parse_postgres_builtin(live.name()).as_ref(),
                "{sql}",
            );
        }
    }
    let null_row = null_row.unwrap();
    assert_eq!(null_row.get::<_, Option<i64>>("id"), None);
    assert_eq!(null_row.get::<_, Option<&str>>("label"), None);
}
