#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]

use schema_conform::{
    Dialect, QueryDescription, QueryTypeError, QueryTypeOptions, Schema, postgres,
    schema::{ColumnType, IntegerWidth},
};

fn describe(ddl: &str, sql: &str) -> Result<QueryDescription, QueryTypeError> {
    let schema = Schema::parse(ddl, Dialect::Postgres).unwrap();
    postgres::describe_query(&schema, sql, &QueryTypeOptions::default())
}

#[test]
fn accepts_postgres_row_locks_inside_rows_from_arguments() {
    let ddl = "CREATE TABLE entries (id bigint PRIMARY KEY)";
    let bigint = ColumnType::Integer(IntegerWidth::Big);
    for locking in ["FOR KEY SHARE", "FOR NO KEY UPDATE"] {
        let subquery = format!("SELECT id FROM entries WHERE id = $1 {locking}");
        let derived = format!("SELECT id FROM ({subquery}) AS locked");
        for argument in [&subquery, &derived] {
            let sql = format!(
                "SELECT value FROM ROWS FROM (generate_series(1::bigint, ({argument}))) AS r(value)"
            );
            let description = describe(ddl, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            assert_eq!(description.parameter_types["$1"], bigint);
            assert_eq!(description.columns[0].column_type, bigint);
        }
    }
}

#[test]
fn preserves_for_in_rows_from_argument_expressions() {
    let ddl = "CREATE TABLE entries (value text, share integer)";
    let sql = "SELECT * FROM ROWS FROM (generate_series(1, (
                   SELECT length(substring(update FROM 1 FOR key share))
                   FROM entries AS e(update, share)
               )))";
    assert!(matches!(describe(ddl, sql), Err(QueryTypeError::Parse(_))));
}

#[test]
fn accepts_collations_in_table_function_record_definitions() {
    for source in [
        r#"jsonb_to_record($1) AS r(label varchar(10) COLLATE pg_catalog."C", tags text[] COLLATE "C")"#,
        r#"jsonb_to_record($1) r(label varchar(10) COLLATE pg_catalog."C", tags text[] COLLATE "C")"#,
        r#"jsonb_to_record($1) AS (label varchar(10) COLLATE pg_catalog."C", tags text[] COLLATE "C")"#,
        r#"ROWS FROM (jsonb_to_record($1) AS (label varchar(10) COLLATE pg_catalog."C", tags text[] COLLATE "C"))"#,
        r#"ROWS FROM (jsonb_to_record($1)) AS r(label varchar(10) COLLATE pg_catalog."C", tags text[] COLLATE "C")"#,
        r#"LATERAL jsonb_to_record($1) AS r(label varchar(10) COLLATE pg_catalog."C", tags text[] COLLATE "C")"#,
    ] {
        let sql = format!("SELECT * FROM {source}");
        let description = describe("", &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(
            description.parameter_types["$1"],
            ColumnType::Json { binary: true }
        );
        let [label, tags] = &description.columns[..] else {
            panic!("{sql}: {description:?}");
        };
        assert_eq!(label.name, "label");
        assert_eq!(label.column_type, ColumnType::Varchar(Some(10)));
        assert_eq!(tags.name, "tags");
        assert_eq!(
            tags.column_type,
            ColumnType::Array(Box::new(ColumnType::Text))
        );
        assert!(label.nullable && tags.nullable);
    }
}

#[test]
fn rejects_collation_on_noncollatable_record_types() {
    for source in [
        r#"jsonb_to_record($1) AS r(id integer COLLATE "C")"#,
        r#"jsonb_to_record($1) AS (ids integer[] COLLATE "C")"#,
        r#"ROWS FROM (jsonb_to_record($1) AS (id pg_catalog."char" COLLATE "C"))"#,
    ] {
        let sql = format!("SELECT * FROM {source}");
        let error = describe("", &sql).unwrap_err();
        assert!(
            error.to_string().contains("noncollatable type"),
            "{sql}: {error}"
        );
    }
}

#[test]
fn rejects_malformed_record_collations() {
    for source in [
        "jsonb_to_record($1) AS r(label text COLLATE)",
        "jsonb_to_record($1) AS (label text COLLATE 'C')",
        "ROWS FROM (jsonb_to_record($1) AS (label text COLLATE pg_catalog.))",
    ] {
        let sql = format!("SELECT * FROM {source}");
        assert!(
            matches!(describe("", &sql), Err(QueryTypeError::Parse(_))),
            "{sql}"
        );
    }
}

#[test]
fn validates_pseudo_types_in_record_definitions() {
    let sql = "SELECT * FROM jsonb_to_record($1) AS r(item record, items record[])";
    let description = describe("", sql).unwrap();
    let record = ColumnType::PostgresSpecific("record".into());
    assert_eq!(description.columns[0].column_type, record);
    assert_eq!(
        description.columns[1].column_type,
        ColumnType::Array(Box::new(record))
    );

    for source in [
        "jsonb_to_record($1) AS r(item void)",
        "ROWS FROM (jsonb_to_record($1) AS (item pg_catalog.void))",
    ] {
        let sql = format!("SELECT * FROM {source}");
        let error = describe("", &sql).unwrap_err();
        assert!(
            error.to_string().contains("pseudo-type void"),
            "{sql}: {error}"
        );
    }
}

#[test]
fn preserves_collation_expressions_in_join_conditions() {
    let ddl = "CREATE TABLE entries (label text NOT NULL)";
    let sql = r#"SELECT l.label FROM entries AS l JOIN entries AS r ON (true)
                 AND (l.label COLLATE "C" = r.label)"#;
    let description = describe(ddl, sql).unwrap();
    assert_eq!(description.columns[0].column_type, ColumnType::Text);
}
