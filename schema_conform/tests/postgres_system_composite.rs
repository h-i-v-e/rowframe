#![cfg(feature = "postgres-offline")]

use schema_conform::{
    QueryDescription, QueryTypeError, QueryTypeOptions, Schema, postgres::describe_query,
    schema::ColumnType,
};

const DDL: &str = r#"
    CREATE FUNCTION public.classes() RETURNS SETOF pg_catalog.pg_class
        LANGUAGE sql AS $$ SELECT * FROM pg_catalog.pg_class $$;
    CREATE FUNCTION public.class_array() RETURNS pg_class[]
        LANGUAGE sql AS $$ SELECT ARRAY[]::pg_catalog.pg_class[] $$;
    CREATE FUNCTION public.roles() RETURNS SETOF pg_catalog.pg_roles
        LANGUAGE sql AS $$ SELECT * FROM pg_catalog.pg_roles $$;
"#;

fn describe(schema: &Schema, sql: &str) -> Result<QueryDescription, QueryTypeError> {
    describe_query(schema, sql, &QueryTypeOptions::default())
}

#[test]
fn ddl_keeps_system_type_identity_and_requires_catalog_metadata_to_expand_fields() {
    let schema = Schema::parse_postgres_for_queries(DDL, &[], &[]).unwrap();
    let composite = ColumnType::PostgresSpecific("pg_catalog.pg_class".into());
    assert_eq!(
        describe(&schema, "SELECT public.classes() AS class")
            .unwrap()
            .columns[0]
            .column_type,
        composite
    );
    assert_eq!(
        describe(&schema, "SELECT * FROM public.class_array()")
            .unwrap()
            .columns[0]
            .column_type,
        ColumnType::Array(Box::new(composite))
    );

    for (sql, identity) in [
        ("SELECT * FROM public.classes()", "pg_catalog.pg_class"),
        (
            "SELECT * FROM unnest(public.class_array())",
            "pg_catalog.pg_class",
        ),
        ("SELECT * FROM public.roles()", "pg_catalog.pg_roles"),
    ] {
        assert!(matches!(
            describe(&schema, sql),
            Err(QueryTypeError::Unsupported { feature }) if feature.contains(identity)
        ));
    }
}

#[test]
fn imported_system_composite_fields_expand_with_their_namespace() {
    let schema = Schema::from_postgres_catalog(
        r#"{
            "version": 2,
            "namespaces": ["public"],
            "types": [],
            "relations": [{
                "schema": "public", "name": "class_archive", "kind": "table",
                "columns": [{"name": "relations", "nullable": false,
                    "type": {"kind": "builtin", "name": "pg_class",
                        "spelling": "pg_catalog.pg_class", "array": true}}],
                "keys": []
            }],
            "routines": [{
                "schema": "public", "name": "classes", "args": [],
                "result": {"kind": "builtin", "name": "pg_class",
                    "spelling": "pg_class", "array": false}
            }, {
                "schema": "public", "name": "roles", "args": [],
                "result": {"kind": "builtin", "name": "pg_roles",
                    "spelling": "pg_catalog.pg_roles", "array": false}
            }],
            "composites": [{
                "schema": "pg_catalog", "name": "pg_class",
                "columns": [{"name": "oid",
                    "type": {"kind": "builtin", "name": "oid", "spelling": "oid", "array": false}},
                    {"name": "relname", "type": {"kind": "builtin", "name": "name",
                        "spelling": "name", "array": false}}]
            }, {
                "schema": "pg_catalog", "name": "pg_roles",
                "columns": [{"name": "rolname",
                    "type": {"kind": "builtin", "name": "name", "spelling": "name", "array": false}}]
            }]
        }"#,
    )
    .unwrap();
    let expected = [
        ("oid", ColumnType::PostgresSpecific("oid".into())),
        ("relname", ColumnType::PostgresSpecific("name".into())),
    ];
    for sql in [
        "SELECT * FROM public.classes()",
        "SELECT c.* FROM public.class_archive a, unnest(a.relations) c",
    ] {
        let description = describe(&schema, sql).unwrap();
        assert!(
            description
                .columns
                .iter()
                .map(|column| { (column.name.as_str(), &column.column_type) })
                .eq(expected.iter().map(|(name, ty)| (*name, ty))),
            "{sql}"
        );
    }
    assert_eq!(
        describe(&schema, "SELECT * FROM public.roles()")
            .unwrap()
            .columns[0]
            .name,
        "rolname"
    );
}

#[cfg(feature = "postgres-catalog")]
#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn system_composites_expand_to_the_live_catalog_shape() {
    use postgres::{Client, NoTls};
    use schema_conform::postgres::export_query_catalog;

    let url = std::env::var("SCHEMA_CONFORM_TEST_DATABASE_URL").unwrap();
    let mut client = Client::connect(&url, NoTls).unwrap();
    let namespace = format!("sc_system_composite_{}", std::process::id());
    let ddl = DDL.replace("public.", &format!("{namespace}."));
    client
        .batch_execute(&format!(
            "CREATE SCHEMA {namespace}; {ddl}
         CREATE TABLE {namespace}.activity_archive (entries pg_catalog.pg_stat_activity[]);"
        ))
        .unwrap();

    let snapshot = export_query_catalog(&mut client, &[&namespace]);
    let queries = [
        format!("SELECT * FROM {namespace}.classes()"),
        format!("SELECT * FROM unnest({namespace}.class_array())"),
        format!("SELECT * FROM {namespace}.roles()"),
        format!("SELECT e.* FROM {namespace}.activity_archive a, unnest(a.entries) e"),
    ];
    let statements = queries
        .iter()
        .map(|sql| client.prepare(sql))
        .collect::<Result<Vec<_>, _>>();
    client
        .batch_execute(&format!("DROP SCHEMA {namespace} CASCADE"))
        .unwrap();

    let schema = Schema::from_postgres_catalog(&snapshot.unwrap()).unwrap();
    for (sql, statement) in queries.iter().zip(statements.unwrap()) {
        let description = describe(&schema, sql).unwrap();
        let offline = description
            .columns
            .iter()
            .map(|column| column.name.as_str());
        let live = statement.columns().iter().map(|column| column.name());
        assert!(offline.eq(live), "{sql}");
    }
}
