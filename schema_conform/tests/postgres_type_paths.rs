#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]

use schema_conform::{
    QueryTypeOptions, Schema, postgres,
    schema::{ColumnType, IntegerWidth},
};

const DDL: &str = r#"
    CREATE SCHEMA app;
    CREATE TYPE public.oid AS ENUM ('oid');
    CREATE TYPE public.name AS ENUM ('name');
    CREATE TYPE public."Name" AS ENUM ('Name');
    CREATE TYPE public.text AS ENUM ('text');
    CREATE TYPE public.int8 AS ENUM ('int8');
    CREATE TABLE app.oid (id bigint);
    CREATE TYPE app.name AS (id bigint);
    CREATE TABLE public.items (builtin_name name, custom_name public.name);
    CREATE TYPE public.item AS (id oid, label name, custom public.name, samples oid[]);
    CREATE FUNCTION public.get_item() RETURNS SETOF public.item
        LANGUAGE sql AS $$ SELECT NULL::public.item $$;
    CREATE FUNCTION public.oid_argument(input oid) RETURNS oid
        LANGUAGE sql AS $$ SELECT input $$;
"#;

fn columns(schema: &Schema, path: &[&str], sql: &str) -> Vec<ColumnType> {
    postgres::describe_query(
        schema,
        sql,
        &QueryTypeOptions {
            search_path: path.iter().map(|schema| (*schema).into()).collect(),
            ..QueryTypeOptions::default()
        },
    )
    .unwrap_or_else(|error| panic!("{sql}: {error}"))
    .columns
    .into_iter()
    .map(|column| column.column_type)
    .collect()
}

fn specific(name: &str) -> ColumnType {
    ColumnType::PostgresSpecific(name.into())
}

#[test]
fn catalog_types_precede_user_types_unless_reordered() {
    let schema = Schema::parse_postgres_for_queries(DDL, &[], &[]).unwrap();
    let sql = "SELECT NULL::oid AS id, NULL::name[] AS labels, NULL::text AS description";
    let builtin = [
        specific("oid"),
        ColumnType::Array(Box::new(specific("name"))),
        ColumnType::Text,
    ];
    for path in [
        &[][..],
        &["public"][..],
        &["pg_catalog", "public"][..],
        &["app", "public"][..],
    ] {
        assert_eq!(columns(&schema, path, sql), builtin);
    }
    assert_eq!(
        columns(&schema, &["public", "pg_catalog"], sql),
        [
            specific("public.oid"),
            ColumnType::Array(Box::new(specific("public.name"))),
            specific("public.text"),
        ]
    );
    assert_eq!(
        columns(&schema, &["app", "public", "pg_catalog"], sql),
        [
            specific("app.oid"),
            ColumnType::Array(Box::new(specific("app.name"))),
            specific("public.text"),
        ]
    );
}

#[test]
fn qualification_quoting_and_sql_aliases_preserve_type_identity() {
    let schema = Schema::parse_postgres_for_queries(DDL, &[], &[]).unwrap();
    assert_eq!(
        columns(
            &schema,
            &["public", "pg_catalog"],
            r#"
        SELECT NULL::"pg_catalog"."oid" AS builtin,
               NULL::public.oid AS custom,
               NULL::"Name" AS mixed_case,
               NULL::int8 AS named_int8,
               NULL::bigint AS standard_bigint
    "#
        ),
        [
            specific("oid"),
            specific("public.oid"),
            specific("public.\"Name\""),
            specific("public.int8"),
            ColumnType::Integer(IntegerWidth::Big)
        ]
    );
    assert_eq!(
        columns(
            &schema,
            &["pg_catalog"],
            "SELECT NULL::public.oid AS custom"
        ),
        [specific("public.oid")]
    );
    assert!(
        postgres::describe_query(
            &schema,
            r#"SELECT NULL::"PG_CATALOG".oid AS missing"#,
            &QueryTypeOptions::default()
        )
        .is_err()
    );
}

#[test]
fn declarations_use_catalog_types_and_honor_qualification() {
    let schema = Schema::parse_postgres_for_queries(DDL, &[], &[]).unwrap();
    assert_eq!(
        columns(&schema, &[], "SELECT * FROM public.items"),
        [specific("name"), specific("public.name")]
    );
    assert_eq!(
        columns(
            &schema,
            &["public", "pg_catalog"],
            "SELECT * FROM public.get_item()"
        ),
        [
            specific("oid"),
            specific("name"),
            specific("public.name"),
            ColumnType::Array(Box::new(specific("oid"))),
        ]
    );
    assert_eq!(
        columns(&schema, &[], "SELECT public.oid_argument(1::oid) AS id"),
        [specific("oid")]
    );
    assert_eq!(
        columns(
            &schema,
            &[],
            "SELECT * FROM jsonb_to_record('{}') AS r(id oid, label public.name)"
        ),
        [specific("oid"), specific("public.name")]
    );
}
