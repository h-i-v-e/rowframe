#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]

use schema_conform::{
    Dialect, QueryDescription, QueryTypeOptions, Schema, postgres,
    schema::{ColumnType, IntegerWidth},
};

const INT: ColumnType = ColumnType::Integer(IntegerWidth::Regular);

const DDL: &str = r#"
    CREATE SCHEMA fixture;
    CREATE FUNCTION fixture.total(prefix integer, VARIADIC "values" integer[])
        RETURNS integer LANGUAGE sql AS $$ SELECT $1 $$;
    CREATE FUNCTION fixture.list(prefix integer, VARIADIC items integer[])
        RETURNS TABLE (value integer) LANGUAGE sql AS $$ SELECT $1 $$;
    CREATE FUNCTION fixture.first_item(VARIADIC items anyarray)
        RETURNS anyelement LANGUAGE sql AS $$ SELECT $1[1] $$;
    CREATE FUNCTION fixture.with_long_name(prefix integer, VARIADIC "schema_conform variadic argument" integer[])
        RETURNS integer LANGUAGE sql AS $$ SELECT $1 $$;
    CREATE FUNCTION fixture.take_array(items integer[])
        RETURNS integer LANGUAGE sql AS $$ SELECT $1[1] $$;
    CREATE FUNCTION fixture.total(v boolean)
        RETURNS boolean LANGUAGE sql AS $$ SELECT $1 $$;
"#;

fn schema() -> Schema {
    Schema::parse(DDL, Dialect::Postgres).unwrap()
}

fn describe(schema: &Schema, sql: &str) -> QueryDescription {
    postgres::describe_query(schema, sql, &QueryTypeOptions::default())
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn reject(schema: &Schema, sql: &str) {
    let result = postgres::describe_query(schema, sql, &QueryTypeOptions::default());
    assert!(result.is_err(), "{sql}: {result:?}");
}

#[test]
fn resolves_expanded_and_array_forms_in_all_call_positions() {
    let schema = schema();
    for sql in [
        "SELECT fixture.total(1, 2, 3) AS result",
        "SELECT fixture.total(1, VARIADIC ARRAY[2, 3]) AS result",
        "SELECT fixture.total(1, VARIADIC /* array */ ARRAY[]::integer[]) AS result",
        "SELECT fixture.total(prefix => 1, VARIADIC \"values\" => ARRAY[2, 3]) AS result",
        "SELECT fixture.total(1, VARIADIC \"values\" := ARRAY[2, 3]) AS result",
        "SELECT fixture.first_item(VARIADIC ARRAY[2, 3]) AS result",
        "SELECT fixture.first_item(2, 3) AS result",
        "SELECT fixture.take_array(VARIADIC ARRAY[2, 3]) AS result",
        "SELECT fixture.with_long_name(prefix => 1, VARIADIC \"schema_conform variadic argument\" => ARRAY[2, 3]) AS result",
        "SELECT fixture.total(fixture.total(1, VARIADIC ARRAY[2]), VARIADIC ARRAY[3]) AS result",
        "SELECT * FROM fixture.list(1, VARIADIC ARRAY[2, 3])",
        "SELECT * FROM fixture.list(prefix => 1, VARIADIC items => ARRAY[2, 3])",
        "SELECT * FROM ROWS FROM (fixture.list(1, VARIADIC ARRAY[2, 3]), generate_series(1, 2))",
        "SELECT * FROM ROWS FROM (fixture.list(prefix => 1, VARIADIC items => ARRAY[2, 3]))",
    ] {
        assert_eq!(describe(&schema, sql).columns[0].column_type, INT, "{sql}");
    }

    let sql = "SELECT * FROM ROWS FROM (fixture.list(1, VARIADIC $1))";
    let result = describe(&schema, sql);
    assert_eq!(
        result.parameter_types["$1"],
        ColumnType::Array(Box::new(INT))
    );
    assert_eq!(result.columns[0].name, "value");
}

#[test]
fn rejects_unmarked_named_variadics_and_incorrect_array_arguments() {
    let schema = schema();
    for sql in [
        "SELECT fixture.total(prefix => 1, \"values\" => ARRAY[2, 3]) AS result",
        "SELECT fixture.total(1, \"values\" => ARRAY[2, 3]) AS result",
        "SELECT fixture.total(1, VARIADIC 2) AS result",
        "SELECT fixture.total(1, VARIADIC ARRAY[2], 3) AS result",
        "SELECT fixture.total(1, VARIADIC ARRAY[2], VARIADIC ARRAY[3]) AS result",
        "SELECT fixture.total(\"values\" => ARRAY[2, 3], VARIADIC prefix => 1) AS result",
        "SELECT fixture.total(1, \"values\" => VARIADIC ARRAY[2, 3]) AS result",
        "SELECT fixture.total(1) AS result",
        "SELECT * FROM fixture.list(prefix => 1, items => ARRAY[2, 3])",
        "SELECT * FROM ROWS FROM (fixture.list(prefix => 1, items => ARRAY[2, 3]))",
        "SELECT * FROM unnest(ARRAY[1], VARIADIC ARRAY[2])",
        "SELECT 1 IN (VARIADIC ARRAY[1]) AS result",
        "SELECT CAST(VARIADIC 1 AS integer) AS result",
        "SELECT coalesce(VARIADIC ARRAY[1]) AS result",
    ] {
        reject(&schema, sql);
    }

    assert_eq!(
        describe(&schema, "SELECT fixture.total(v => true) AS result").columns[0].column_type,
        ColumnType::Boolean,
    );
}

#[test]
fn handles_builtin_typed_and_any_variadics() {
    let schema = schema();
    for (sql, expected) in [
        (
            "SELECT json_extract_path('{}'::json, VARIADIC ARRAY['value']) AS result",
            ColumnType::Json { binary: false },
        ),
        (
            "SELECT json_extract_path(from_json => '{}'::json, VARIADIC path_elems => ARRAY['value']) AS result",
            ColumnType::Json { binary: false },
        ),
        (
            "SELECT concat(VARIADIC ARRAY['value']) AS result",
            ColumnType::Text,
        ),
        (
            "SELECT * FROM ROWS FROM (concat(VARIADIC ARRAY['value']))",
            ColumnType::Text,
        ),
        ("SELECT * FROM unnest(VARIADIC ARRAY[1])", INT),
    ] {
        assert_eq!(
            describe(&schema, sql).columns[0].column_type,
            expected,
            "{sql}"
        );
    }
    for sql in [
        "SELECT json_extract_path(from_json => '{}'::json, path_elems => ARRAY['value']) AS result",
        "SELECT concat(VARIADIC 'value') AS result",
        "SELECT concat(VARIADIC 1) AS result",
        "SELECT concat(VARIADIC NULL) AS result",
        "SELECT concat(ALL VARIADIC ARRAY['value']) AS result",
    ] {
        reject(&schema, sql);
    }
}
