#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]

use schema_conform::{QueryTypeError, QueryTypeOptions, Schema, postgres, schema::ColumnType};

const DDL: &str = "
    CREATE TYPE mood AS ENUM ('sad', 'happy');
    CREATE TYPE color AS ENUM ('red', 'blue');
    CREATE TYPE pair AS (id bigint, label text);
    CREATE FUNCTION echo_enum(anyenum) RETURNS anyenum
        LANGUAGE sql AS $$ SELECT $1 $$;
    CREATE FUNCTION choose_enum(anyelement, anyenum) RETURNS anyenum
        LANGUAGE sql AS $$ SELECT $2 $$;
";

#[test]
fn resolves_enum_function_results() {
    let schema = Schema::parse_postgres_for_queries(DDL, &[], &[]).unwrap();
    let options = QueryTypeOptions::default();
    let mood = ColumnType::PostgresSpecific("public.mood".into());

    for sql in [
        "SELECT * FROM echo_enum('happy'::mood)",
        "SELECT echo_enum('happy'::mood) AS mood",
    ] {
        let description = postgres::describe_query(&schema, sql, &options).unwrap();
        assert_eq!(description.columns.len(), 1, "{sql}");
        assert_eq!(description.columns[0].column_type, mood, "{sql}");
    }

    let description =
        postgres::describe_query(&schema, "SELECT * FROM enum_range(NULL::mood)", &options)
            .unwrap();
    assert_eq!(description.columns.len(), 1);
    assert_eq!(
        description.columns[0].column_type,
        ColumnType::Array(Box::new(mood))
    );
}

#[test]
fn infers_anyenum_from_another_polymorphic_argument() {
    let schema = Schema::parse_postgres_for_queries(DDL, &[], &[]).unwrap();
    let sql = "SELECT * FROM choose_enum(NULL::mood, $1)";
    let description = postgres::describe_query(&schema, sql, &QueryTypeOptions::default()).unwrap();
    let mood = ColumnType::PostgresSpecific("public.mood".into());
    assert_eq!(description.parameter_types["$1"], mood);
    assert_eq!(description.columns[0].column_type, mood);
}

#[test]
fn rejects_non_enum_or_inconsistent_arguments_to_anyenum() {
    let schema = Schema::parse_postgres_for_queries(DDL, &[], &[]).unwrap();
    let options = QueryTypeOptions::default();

    for sql in [
        "SELECT * FROM echo_enum(1)",
        "SELECT * FROM echo_enum(NULL::pair)",
        "SELECT * FROM echo_enum(NULL::mood[])",
        "SELECT * FROM echo_enum('happy')",
        "SELECT * FROM choose_enum(1, NULL)",
        "SELECT * FROM choose_enum(NULL::mood[], NULL)",
        "SELECT * FROM enum_range(NULL::mood, NULL::color)",
    ] {
        let result = postgres::describe_query(&schema, sql, &options);
        assert!(
            matches!(result, Err(QueryTypeError::TypeMismatch { .. })),
            "{sql}: {result:?}"
        );
    }
}
