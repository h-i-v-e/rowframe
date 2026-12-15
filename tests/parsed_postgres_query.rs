#![cfg(all(
    feature = "query-analysis",
    any(feature = "postgres", feature = "postgres-offline")
))]

use schema_conform::{
    Dialect, QueryTypeError, QueryTypeOptions, RowBound, Schema,
    postgres::{self, ParsedQuery},
    schema::{ColumnType, IntegerWidth},
};

#[test]
fn describes_the_same_rows_from_query_with_independent_hints() {
    let schema = Schema::parse("", Dialect::Postgres).unwrap();
    let parsed = ParsedQuery::parse(
        "SELECT r.* FROM ROWS FROM (generate_series($1, $2), generate_series(1, 2))
            WITH ORDINALITY AS r(hinted, regular, ordinal)
            WINDOW w AS (ORDER BY hinted ROWS $3 PRECEDING)",
    )
    .unwrap();

    for width in [IntegerWidth::Big, IntegerWidth::Regular, IntegerWidth::Big] {
        let ty = ColumnType::Integer(width);
        let mut options = QueryTypeOptions::default();
        options.parameter_types.insert("$1".into(), ty.clone());
        let description = parsed.describe(&schema, &options).unwrap();
        assert_eq!(description.parameters, ["$1", "$2", "$3"]);
        assert_eq!(description.parameter_types["$1"], ty);
        assert_eq!(description.parameter_types["$2"], ty);
        assert_eq!(description.parameter_types.get("$3"), None);
        assert_eq!(description.columns[0].name, "hinted");
        assert_eq!(description.columns[0].column_type, ty);
        assert_eq!(description.columns[1].name, "regular");
        assert_eq!(description.columns[2].name, "ordinal");
    }
}

#[test]
fn preserves_row_bound_and_alias_locations_after_lock_rewriting() {
    let schema = Schema::parse(
        "CREATE TABLE entries (id bigint PRIMARY KEY);",
        Dialect::Postgres,
    )
    .unwrap();
    let options = QueryTypeOptions::default();
    let sql = "SELECT id FROM entries WHERE id = $1 FOR NO KEY UPDATE";
    let description = ParsedQuery::parse(sql)
        .unwrap()
        .describe(&schema, &options)
        .unwrap();
    assert_eq!(description.row_bound, RowBound::AtMostOne);
    assert_eq!(
        description,
        postgres::describe_query(&schema, sql, &options).unwrap()
    );

    let parsed = ParsedQuery::parse(
        "WITH locked AS (SELECT id FROM entries WHERE id = $1 FOR KEY SHARE)
SELECT id + 1 FROM locked",
    )
    .unwrap();
    assert!(matches!(
        parsed.describe(&schema, &options),
        Err(QueryTypeError::MissingColumnAlias {
            position: 1,
            span: Some(span),
        }) if span.start_line == 2 && span.start_column == 8
    ));
}

#[test]
fn rejects_input_without_exactly_one_statement() {
    for (sql, count) in [("-- no statement", 0), ("SELECT 1; SELECT 2", 2)] {
        assert!(matches!(
            ParsedQuery::parse(sql),
            Err(QueryTypeError::StatementCount { count: actual }) if count == actual
        ));
    }
}
