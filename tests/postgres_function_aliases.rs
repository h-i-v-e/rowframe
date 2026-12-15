#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]

use schema_conform::{Dialect, QueryTypeError, QueryTypeOptions, Schema, postgres};

fn schema() -> Schema {
    Schema::parse(
        "CREATE TABLE entries (id bigint PRIMARY KEY, numbers integer[] NOT NULL);
         CREATE SCHEMA archive;
         CREATE TABLE archive.entries (id bigint PRIMARY KEY);",
        Dialect::Postgres,
    )
    .unwrap()
}

fn assert_duplicate(schema: &Schema, sql: &str, name: &str) {
    let result = postgres::describe_query(schema, sql, &QueryTypeOptions::default());
    let expected = format!("table name \"{name}\" specified more than once");
    assert!(
        matches!(&result, Err(QueryTypeError::TypeMismatch { message }) if message == &expected),
        "{sql}: {result:?}"
    );
}

#[test]
fn rejects_function_alias_conflicts_when_combining_sources() {
    let schema = schema();
    for (sql, name) in [
        (
            "SELECT * FROM unnest(ARRAY[1,2]) AS Q(x), generate_series(1,2) AS q(y)",
            "q",
        ),
        ("SELECT * FROM entries e, unnest(e.numbers) AS e(x)", "e"),
        (
            "SELECT * FROM entries e CROSS JOIN LATERAL unnest(e.numbers) AS e(x)",
            "e",
        ),
        (
            "SELECT * FROM generate_series(1,2), pg_catalog.generate_series(1,2)",
            "generate_series",
        ),
        (
            "SELECT * FROM public.entries, unnest(ARRAY[1,2]) AS entries(x)",
            "entries",
        ),
        (
            "SELECT * FROM unnest(ARRAY[1,2]) AS q(x),
             ROWS FROM (generate_series(1,2), unnest(ARRAY[1])) AS q(y, z)",
            "q",
        ),
        (
            "SELECT * FROM unnest(ARRAY[1]) AS q(x),
             (generate_series(1,2) AS q(y) CROSS JOIN entries)",
            "q",
        ),
        (
            "SELECT * FROM (unnest(ARRAY[1]) AS q(x)
             JOIN generate_series(1,2) AS s(x) USING (x) AS q) AS hidden",
            "q",
        ),
        (
            "WITH q AS (SELECT 1 AS x) SELECT * FROM q, generate_series(1,2) AS q(y)",
            "q",
        ),
        (
            "UPDATE entries AS e SET id = 1 FROM generate_series(1,2) AS e(x) RETURNING 1 AS value",
            "e",
        ),
        ("SELECT * FROM entries, public.entries", "entries"),
        (
            "DELETE FROM entries AS e USING generate_series(1,2) AS e(x) RETURNING 1 AS value",
            "e",
        ),
    ] {
        assert_duplicate(&schema, sql, name);
    }
}

#[test]
fn permits_distinct_names_and_names_hidden_by_a_query_or_join_boundary() {
    let schema = schema();
    for sql in [
        "SELECT e.id, u.x FROM entries AS e, unnest(e.numbers) AS u(x)",
        "SELECT e.id, u.x FROM entries AS e CROSS JOIN LATERAL unnest(e.numbers) AS u(x)",
        "SELECT * FROM entries e, LATERAL (SELECT * FROM unnest(e.numbers) AS e(x)) AS d",
        "SELECT * FROM entries e WHERE EXISTS (SELECT 1 FROM unnest(e.numbers) AS e(x))",
        "SELECT * FROM unnest(ARRAY[1]) AS q(x),
         (generate_series(1,2) AS q(y) CROSS JOIN entries) AS j",
        "SELECT * FROM unnest(ARRAY[1,2]) AS q(x), generate_series(1,2) AS \"Q\"(y)",
        "SELECT public.entries.id, archive.entries.id FROM public.entries, archive.entries",
    ] {
        let result = postgres::describe_query(&schema, sql, &QueryTypeOptions::default());
        assert!(result.is_ok(), "{sql}: {result:?}");
    }
}
