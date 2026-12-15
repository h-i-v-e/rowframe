#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]

use schema_conform::{
    QueryTypeError, QueryTypeOptions, Schema, postgres,
    schema::{ColumnType, IntegerWidth},
};

const INT: ColumnType = ColumnType::Integer(IntegerWidth::Regular);
const BIG: ColumnType = ColumnType::Integer(IntegerWidth::Big);

const ROUTINES: &str = "
    CREATE SCHEMA first_choice;
    CREATE SCHEMA second_choice;
    CREATE SCHEMA hidden;
    CREATE FUNCTION public.pick(integer) RETURNS boolean LANGUAGE sql AS $$ SELECT true $$;
    CREATE FUNCTION first_choice.pick(integer) RETURNS text LANGUAGE sql AS $$ SELECT 'a' $$;
    CREATE FUNCTION second_choice.pick(integer) RETURNS bigint LANGUAGE sql AS $$ SELECT 1 $$;
    CREATE FUNCTION second_choice.pick(text) RETURNS text LANGUAGE sql AS $$ SELECT $1 $$;
    CREATE FUNCTION hidden.pick(smallint) RETURNS jsonb LANGUAGE sql AS $$ SELECT '{}'::jsonb $$;
    CREATE FUNCTION hidden.private_pick() RETURNS text LANGUAGE sql AS $$ SELECT 'private' $$;
    CREATE FUNCTION first_choice.length(text) RETURNS boolean LANGUAGE sql AS $$ SELECT true $$;
";

fn options(path: &[&str]) -> QueryTypeOptions {
    QueryTypeOptions {
        search_path: path.iter().map(|&schema| schema.into()).collect(),
        ..QueryTypeOptions::default()
    }
}

fn assert_type(schema: &Schema, sql: &str, path: &[&str], expected: ColumnType) {
    let description = postgres::describe_query(schema, sql, &options(path))
        .unwrap_or_else(|error| panic!("{sql} on {path:?}: {error}"));
    assert_eq!(description.columns.len(), 1, "{sql}");
    assert_eq!(
        description.columns[0].column_type, expected,
        "{sql} on {path:?}"
    );
}

#[test]
fn finds_qualified_routines_outside_the_search_path() {
    let schema = Schema::parse_postgres_for_queries(ROUTINES, &[], &[]).unwrap();
    assert_type(
        &schema,
        "SELECT pick(1) AS result",
        &[],
        ColumnType::Boolean,
    );
    assert_type(&schema, "SELECT second_choice.pick(1) AS result", &[], BIG);
    assert_type(
        &schema,
        "SELECT hidden.private_pick() AS result",
        &[],
        ColumnType::Text,
    );
    assert!(matches!(
        postgres::describe_query(&schema, "SELECT private_pick() AS result", &options(&[])),
        Err(QueryTypeError::UnknownFunction { .. })
    ));
}

#[test]
fn hides_only_matching_overloads_in_later_namespaces() {
    let schema = Schema::parse_postgres_for_queries(ROUTINES, &[], &[]).unwrap();
    let path = ["first_choice", "second_choice", "first_choice"];
    assert_type(&schema, "SELECT pick(1) AS result", &path, ColumnType::Text);
    assert_type(
        &schema,
        "SELECT pick('label'::text) AS result",
        &path,
        ColumnType::Text,
    );
    assert_type(
        &schema,
        "SELECT pick(1::smallint) AS result",
        &path,
        ColumnType::Text,
    );
    assert_type(
        &schema,
        "SELECT pick(1) AS result",
        &["second_choice", "first_choice"],
        BIG,
    );
}

#[test]
fn respects_implicit_and_explicit_catalog_precedence() {
    let schema = Schema::parse_postgres_for_queries(ROUTINES, &[], &[]).unwrap();
    let sql = "SELECT length('label'::text) AS result";
    assert_type(&schema, sql, &["first_choice"], INT);
    assert_type(
        &schema,
        sql,
        &["first_choice", "pg_catalog"],
        ColumnType::Boolean,
    );
    assert_type(
        &schema,
        "SELECT pg_catalog.length('label'::text) AS result",
        &["first_choice", "pg_catalog"],
        INT,
    );
}

#[cfg(feature = "postgres-offline")]
#[test]
fn imports_same_name_and_signature_in_distinct_namespaces() {
    let snapshot = r#"{
        "version": 2,
        "namespaces": ["first_choice", "second_choice"],
        "types": [],
        "relations": [],
        "routines": [
            {"schema": "first_choice", "name": "marker", "args": [],
             "result": {"kind": "builtin", "name": "text", "spelling": "text", "array": false}},
            {"schema": "second_choice", "name": "marker", "args": [],
             "result": {"kind": "builtin", "name": "int8", "spelling": "bigint", "array": false}}
        ]
    }"#;
    let mislabeled = snapshot.replace(r#""version": 2"#, r#""version": 1"#);
    assert!(Schema::from_postgres_catalog(&mislabeled).is_err());
    let schema = Schema::from_postgres_catalog(snapshot).unwrap();
    assert_type(
        &schema,
        "SELECT marker() AS result",
        &["second_choice", "first_choice"],
        BIG,
    );
    assert_type(
        &schema,
        "SELECT first_choice.marker() AS result",
        &[],
        ColumnType::Text,
    );
}
