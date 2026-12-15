#![cfg(feature = "postgres-offline")]

#[cfg(feature = "postgres-catalog")]
use postgres::{Client, NoTls};
use schema_conform::{
    Error, MigrationOptions, QueryTypeOptions, RowBound, Schema, Target,
    postgres::describe_query,
    schema::{ColumnType, IntegerWidth},
};
#[cfg(feature = "postgres-catalog")]
use schema_conform::{QueryTypeError, postgres::export_query_catalog};

const BUILTIN_ONLY: &str = r#"{
    "version": 1,
    "namespaces": ["public"],
    "types": [],
    "relations": [{
        "schema": "public", "name": "thing", "kind": "table",
        "columns": [{
            "name": "id", "nullable": false,
            "type": {"kind": "builtin", "name": "int8", "spelling": "bigint", "array": false}
        }],
        "keys": [{"name": "thing_pk", "kind": "primary_key", "columns": ["id"]}]
    }]
}"#;

#[test]
fn imported_builtin_only_catalog_is_read_only() {
    let schema = Schema::from_postgres_catalog(BUILTIN_ONLY).unwrap();
    let description = describe_query(
        &schema,
        "SELECT id FROM thing WHERE id = $1",
        &QueryTypeOptions::default(),
    )
    .unwrap();
    assert_eq!(description.row_bound, RowBound::AtMostOne);
    assert_eq!(
        description.parameter_types["$1"],
        ColumnType::Integer(IntegerWidth::Big)
    );
    let targets = [
        Target::Postgres,
        #[cfg(feature = "sqlite")]
        Target::Sqlite,
        #[cfg(feature = "mariadb")]
        Target::MariaDb { database: "app" },
    ];
    for target in targets {
        let error = schema
            .validate_for(&[target], &MigrationOptions::default())
            .unwrap_err();
        let Error::TargetValidation { source, .. } = error else {
            panic!("expected a validation error for {target:?}, got {error}");
        };
        if !cfg!(feature = "postgres") && matches!(target, Target::Postgres) {
            assert!(matches!(
                *source,
                Error::FeatureDisabled {
                    feature: "postgres"
                }
            ));
        } else {
            assert!(
                matches!(&*source, Error::Unsupported(message) if message.contains("query catalog"))
            );
        }
    }
}

#[test]
fn only_catalogs_with_direct_mutation_metadata_prove_returning_bounds() {
    let current = BUILTIN_ONLY.replace(
        "\"kind\": \"table\"",
        "\"kind\": \"table\", \"direct_mutations\": true",
    );
    for (snapshot, expected) in [
        (BUILTIN_ONLY, RowBound::Unknown),
        (&current, RowBound::AtMostOne),
    ] {
        let schema = Schema::from_postgres_catalog(snapshot).unwrap();
        for sql in [
            "INSERT INTO thing (id) VALUES ($1) RETURNING id",
            "DELETE FROM thing WHERE id = $1 RETURNING id",
        ] {
            let description = describe_query(&schema, sql, &QueryTypeOptions::default()).unwrap();
            assert_eq!(description.row_bound, expected, "{sql}");
        }
    }
}

#[test]
fn rejects_unknown_version_and_keys_referencing_unknown_columns() {
    let current = BUILTIN_ONLY.replace("\"version\": 1", "\"version\": 2");
    Schema::from_postgres_catalog(&current).unwrap();
    let future = BUILTIN_ONLY.replace("\"version\": 1", "\"version\": 3");
    assert!(matches!(
        Schema::from_postgres_catalog(&future),
        Err(Error::InvalidSchema(message)) if message.contains("unsupported version 3")
    ));
    let malformed = BUILTIN_ONLY.replace("\"columns\": [\"id\"]", "\"columns\": [\"typo\"]");
    assert!(matches!(
        Schema::from_postgres_catalog(&malformed),
        Err(Error::InvalidSchema(message)) if message.contains("thing_pk")
    ));
}

#[test]
fn imports_extension_membership_and_typmods_from_a_catalog() {
    let snapshot = r#"{
        "version": 1,
        "namespaces": ["app"],
        "types": [{
            "schema": "Spatial", "name": "geometry", "enum_labels": null, "extension": "postgis"
        }],
        "relations": [{
            "schema": "app", "name": "place", "kind": "table",
            "columns": [{
                "name": "point", "nullable": false,
                "type": {"kind": "custom", "schema": "Spatial", "name": "geometry",
                         "modifiers": "(Point,4326)", "array": false}
            }],
            "keys": []
        }]
    }"#;
    let schema = Schema::from_postgres_catalog(snapshot).unwrap();
    let external = schema.postgres_external_types().next().unwrap();
    assert_eq!(external.sql_name, r#""Spatial".geometry"#);
    assert_eq!(external.extension, Some("postgis"));
    let described = describe_query(
        &schema,
        "INSERT INTO app.place VALUES ($1) RETURNING point",
        &QueryTypeOptions::default(),
    )
    .unwrap();
    assert_eq!(
        described.parameter_types["$1"],
        ColumnType::PostgresSpecific(r#""Spatial".geometry"#.into()),
    );
    assert_eq!(
        described.columns[0].column_type,
        ColumnType::PostgresSpecific(r#""Spatial".geometry(point,4326)"#.into()),
    );
}

#[cfg(feature = "postgres-catalog")]
#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_POSTGIS_URL with PostGIS installed"]
fn exports_postgis_membership_and_typmods_for_offline_analysis() {
    let url = std::env::var("SCHEMA_CONFORM_TEST_POSTGIS_URL").unwrap();
    let mut client = Client::connect(&url, NoTls).unwrap();
    let extension_schema: String = client
        .query_one(
            "SELECT pg_catalog.quote_ident(n.nspname)
               FROM pg_catalog.pg_extension e
               JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
              WHERE e.extname = 'postgis'",
            &[],
        )
        .unwrap()
        .get(0);
    let name = format!("sc_postgis_{}", std::process::id());
    client
        .batch_execute(&format!(
            "CREATE SCHEMA {name};
             CREATE TABLE {name}.place (
                 point {extension_schema}.geometry(PointZ, 4326) NOT NULL,
                 areas {extension_schema}.geography(Polygon, 4326)[]
             )"
        ))
        .unwrap();
    let snapshot = export_query_catalog(&mut client, &[&name]);
    client
        .batch_execute(&format!("DROP TABLE {name}.place; DROP SCHEMA {name}"))
        .unwrap();
    let schema = Schema::from_postgres_catalog(&snapshot.unwrap()).unwrap();
    let geometry =
        Schema::canonical_postgres_custom_type_name(&format!("{extension_schema}.geometry"))
            .unwrap();
    let geography =
        Schema::canonical_postgres_custom_type_name(&format!("{extension_schema}.geography"))
            .unwrap();
    let extension = schema
        .postgres_external_types()
        .find(|ty| ty.sql_name == geometry)
        .unwrap();
    assert_eq!(extension.extension, Some("postgis"));
    let described = describe_query(
        &schema,
        &format!("SELECT point, areas FROM {name}.place"),
        &QueryTypeOptions::default(),
    )
    .unwrap();
    assert_eq!(
        described.columns[0].column_type,
        ColumnType::PostgresSpecific(format!("{geometry}(pointz,4326)")),
    );
    assert_eq!(
        described.columns[1].column_type,
        ColumnType::Array(Box::new(ColumnType::PostgresSpecific(format!(
            "{geography}(polygon,4326)"
        )))),
    );
}

#[cfg(feature = "postgres-catalog")]
#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn exports_information_schema_when_explicitly_selected() {
    let url = std::env::var("SCHEMA_CONFORM_TEST_DATABASE_URL").unwrap();
    let mut client = Client::connect(&url, NoTls).unwrap();
    let options = QueryTypeOptions::default();
    let snapshot = export_query_catalog(&mut client, &["public"]).unwrap();
    let schema = Schema::from_postgres_catalog(&snapshot).unwrap();
    let columns = "SELECT column_name FROM information_schema.columns";
    assert!(matches!(
        describe_query(&schema, columns, &options),
        Err(QueryTypeError::UnknownTable { .. })
    ));
    assert!(matches!(
        export_query_catalog(&mut client, &["pg_catalog"]),
        Err(Error::InvalidSchema(_))
    ));

    let snapshot = export_query_catalog(&mut client, &["information_schema"]).unwrap();
    let schema = Schema::from_postgres_catalog(&snapshot).unwrap();
    let described = describe_query(&schema, columns, &options).unwrap();
    assert_eq!(described.row_bound, RowBound::Unknown);
    assert!(described.columns[0].nullable);
    assert_eq!(
        described.columns[0].column_type,
        ColumnType::PostgresSpecific("information_schema.sql_identifier".into())
    );

    let query = "SELECT EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema::name = current_schema() AND table_name::name = $1
          AND column_name::name = 'agent_destination'
    ) AS has_agent_destination";
    let description = describe_query(&schema, query, &options).unwrap();
    assert_eq!(description.columns[0].column_type, ColumnType::Boolean);
    assert_eq!(
        description.parameter_types["$1"],
        ColumnType::PostgresSpecific("name".into())
    );
    let statement = client.prepare(query).unwrap();
    assert_eq!(statement.params(), &[postgres::types::Type::NAME]);
    assert_eq!(statement.columns()[0].type_(), &postgres::types::Type::BOOL);

    let bare_domain = "SELECT column_name FROM information_schema.columns WHERE table_name = $1";
    assert!(matches!(
        describe_query(&schema, bare_domain, &options),
        Err(QueryTypeError::Unsupported { .. })
    ));
}

#[cfg(feature = "postgres-catalog")]
#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn exports_live_metadata_for_offline_analysis() {
    let url = std::env::var("SCHEMA_CONFORM_TEST_DATABASE_URL").unwrap();
    let mut client = Client::connect(&url, NoTls).unwrap();
    let app = format!("sc_catalog_{}", std::process::id());
    let shared = format!("{app}_shared");
    let prepare = format!(
        r#"
        CREATE SCHEMA {app};
        CREATE SCHEMA {shared};
        CREATE TYPE {shared}."Booking State" AS ENUM ('held', 'paid');
        ALTER TYPE {shared}."Booking State" ADD VALUE 'cancelled' BEFORE 'held';
        CREATE DOMAIN {shared}.external_tag AS text;
        CREATE TABLE {app}.booking (
            id bigint PRIMARY KEY,
            code text NOT NULL UNIQUE,
            covering text,
            partial text,
            expression text,
            deferrable_key text UNIQUE DEFERRABLE,
            overridden_collation text,
            state {shared}."Booking State" NOT NULL,
            history {shared}."Booking State"[],
            tag {shared}.external_tag,
            amounts numeric(10, 2)[] NOT NULL
        );
        CREATE UNIQUE INDEX covering_idx ON {app}.booking (covering) INCLUDE (state);
        CREATE UNIQUE INDEX expression_idx ON {app}.booking (lower(expression));
        CREATE UNIQUE INDEX partial_idx ON {app}.booking (partial) WHERE partial <> '';
        CREATE UNIQUE INDEX collation_idx ON {app}.booking (overridden_collation COLLATE "C");
        CREATE VIEW {app}.booking_view AS SELECT id, state FROM {app}.booking;
        CREATE MATERIALIZED VIEW {app}.booking_mat AS SELECT id FROM {app}.booking;
        CREATE TABLE {app}.parent (id bigint PRIMARY KEY);
        CREATE TABLE {shared}.child () INHERITS ({app}.parent);
        CREATE TABLE {app}.partitioned (id bigint PRIMARY KEY) PARTITION BY RANGE (id);
        CREATE TABLE {app}.partition_a PARTITION OF {app}.partitioned FOR VALUES FROM (0) TO (20);
        CREATE TABLE {app}.rewrites (id bigint PRIMARY KEY);
        CREATE RULE replace_insert AS ON INSERT TO {app}.rewrites DO INSTEAD
            INSERT INTO {app}.parent VALUES (NEW.id), (NEW.id + 1) RETURNING id;
        "#
    );
    client.batch_execute(&prepare).unwrap();
    let version = client
        .query_one("SHOW server_version_num", &[])
        .unwrap()
        .get::<_, String>(0)
        .parse::<u32>()
        .unwrap();
    if version >= 180000 {
        client
            .batch_execute(&format!(
                "ALTER TABLE {app}.booking ADD COLUMN unchecked integer;
                 INSERT INTO {app}.booking (id, code, state, amounts)
                 VALUES (1, 'code', 'held', '{{}}');
                 ALTER TABLE {app}.booking
                 ADD CONSTRAINT nn_unchecked NOT NULL unchecked NOT VALID;"
            ))
            .unwrap();
    }
    client
        .batch_execute("SET default_transaction_read_only = on")
        .unwrap();
    let snapshot = export_query_catalog(&mut client, &[&app]).unwrap();
    let repeated = export_query_catalog(&mut client, &[&app, &app]).unwrap();
    assert_eq!(snapshot, repeated);
    assert!(matches!(
        export_query_catalog(&mut client, &[&format!("{app}_unknown")]),
        Err(Error::InvalidSchema(message)) if message.contains("unknown namespace")
    ));
    client.batch_execute("BEGIN").unwrap();
    assert!(matches!(
        export_query_catalog(&mut client, &[&app]),
        Err(Error::ActiveTransaction)
    ));
    client
        .batch_execute("ROLLBACK; SET default_transaction_read_only = off")
        .unwrap();
    client
        .batch_execute(&format!("DROP SCHEMA {app}, {shared} CASCADE"))
        .unwrap();
    drop(client);

    let schema = Schema::from_postgres_catalog(&snapshot).unwrap();
    assert!(snapshot.contains(
        "\"enum_labels\": [\n        \"cancelled\",\n        \"held\",\n        \"paid\""
    ));
    assert!(
        !schema
            .tables()
            .unwrap()
            .keys()
            .any(|name| name.schema == shared)
    );
    let options = QueryTypeOptions {
        search_path: vec![app],
        ..Default::default()
    };
    let describe = |sql: &str| describe_query(&schema, sql, &options).unwrap();
    for key in ["id", "code", "covering"] {
        assert_eq!(
            describe(&format!("SELECT id FROM booking WHERE {key} = $1")).row_bound,
            RowBound::AtMostOne,
            "{key}"
        );
    }
    for key in [
        "partial",
        "expression",
        "deferrable_key",
        "overridden_collation",
    ] {
        assert_eq!(
            describe(&format!("SELECT id FROM booking WHERE {key} = $1")).row_bound,
            RowBound::Unknown,
            "{key}"
        );
    }
    assert_eq!(
        describe("SELECT id FROM partitioned WHERE id = $1").row_bound,
        RowBound::AtMostOne
    );
    assert_eq!(
        describe("SELECT id FROM parent WHERE id = $1").row_bound,
        RowBound::Unknown
    );
    for (sql, expected) in [
        (
            "INSERT INTO booking (id) VALUES ($1) RETURNING id",
            RowBound::AtMostOne,
        ),
        (
            "UPDATE partitioned SET id = $2 WHERE id = $1 RETURNING id",
            RowBound::AtMostOne,
        ),
        (
            "DELETE FROM parent WHERE id = $1 RETURNING id",
            RowBound::Unknown,
        ),
        (
            "INSERT INTO booking_view (id) VALUES ($1) RETURNING id",
            RowBound::Unknown,
        ),
        (
            "INSERT INTO rewrites (id) VALUES ($1) RETURNING id",
            RowBound::Unknown,
        ),
    ] {
        assert_eq!(describe(sql).row_bound, expected, "{sql}");
    }
    assert!(describe("SELECT id FROM booking_view").columns[0].nullable);
    assert!(describe("SELECT id FROM booking_mat").columns[0].nullable);
    if version >= 180000 {
        assert!(describe("SELECT unchecked FROM booking").columns[0].nullable);
    }
    let properties = describe("SELECT state, history, tag, amounts FROM booking WHERE state = $1");
    let booking_state = ColumnType::PostgresSpecific(format!("{shared}.\"Booking State\""));
    assert_eq!(properties.parameter_types["$1"], booking_state);
    assert_eq!(properties.columns[0].column_type, booking_state);
    assert!(!properties.columns[0].nullable);
    assert_eq!(
        properties.columns[1].column_type,
        ColumnType::Array(Box::new(booking_state))
    );
    assert_eq!(
        properties.columns[2].column_type,
        ColumnType::PostgresSpecific(format!("{shared}.external_tag"))
    );
    assert_eq!(
        properties.columns[3].column_type,
        ColumnType::Array(Box::new(ColumnType::Decimal {
            precision: Some(10),
            scale: Some(2)
        }))
    );
}

#[cfg(feature = "postgres-catalog")]
#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn exports_independent_scalar_functions_and_scalar_overloads() {
    let url = std::env::var("SCHEMA_CONFORM_TEST_DATABASE_URL").unwrap();
    let mut client = Client::connect(&url, NoTls).unwrap();
    let namespace = format!("sc_catalog_scalar_{}", std::process::id());
    client
        .batch_execute(&format!(
            "CREATE SCHEMA {namespace};
             CREATE FUNCTION {namespace}.lower(varchar) RETURNS bigint
                 LANGUAGE sql AS $$ SELECT 1::bigint $$;
             CREATE FUNCTION {namespace}.independent() RETURNS boolean
                 LANGUAGE sql AS $$ SELECT true $$;"
        ))
        .unwrap();
    let snapshot = export_query_catalog(&mut client, &[&namespace]);
    client
        .batch_execute(&format!("DROP SCHEMA {namespace} CASCADE"))
        .unwrap();

    let schema = Schema::from_postgres_catalog(&snapshot.unwrap()).unwrap();
    let options = QueryTypeOptions {
        search_path: vec![namespace],
        ..Default::default()
    };
    for (sql, expected_name, expected_type) in [
        (
            "SELECT * FROM lower('label'::varchar)",
            "lower",
            ColumnType::Integer(IntegerWidth::Big),
        ),
        (
            "SELECT * FROM independent()",
            "independent",
            ColumnType::Boolean,
        ),
    ] {
        let description = describe_query(&schema, sql, &options).unwrap();
        let [column] = description.columns.as_slice() else {
            panic!(
                "expected one column in {sql}, got {:?}",
                description.columns
            );
        };
        assert_eq!(column.name, expected_name, "{sql}");
        assert_eq!(column.column_type, expected_type, "{sql}");
    }
}

#[cfg(feature = "postgres-catalog")]
#[test]
#[ignore = "requires SCHEMA_CONFORM_TEST_DATABASE_URL"]
fn exports_nested_cross_namespace_composites_from_relations_and_routines() {
    let url = std::env::var("SCHEMA_CONFORM_TEST_DATABASE_URL").unwrap();
    let mut client = Client::connect(&url, NoTls).unwrap();
    let namespace = format!("sc_catalog_composite_{}", std::process::id());
    let shared = format!("{namespace}_shared");
    client
        .batch_execute(&format!(
            "CREATE SCHEMA {namespace};
             CREATE SCHEMA {shared};
             CREATE TYPE {shared}.leaf AS (id bigint);
             CREATE TYPE {shared}.parent AS (children {shared}.leaf[]);
             CREATE TYPE {shared}.routine_result AS (flag boolean);
             CREATE TABLE {namespace}.entry (parents {shared}.parent[] NOT NULL);
             CREATE FUNCTION {namespace}.entry_flag() RETURNS {shared}.routine_result
                 LANGUAGE sql AS $$ SELECT ROW(true)::{shared}.routine_result $$;"
        ))
        .unwrap();
    let snapshot = export_query_catalog(&mut client, &[&namespace]);
    client
        .batch_execute(&format!("DROP SCHEMA {namespace}, {shared} CASCADE"))
        .unwrap();

    let schema = Schema::from_postgres_catalog(&snapshot.unwrap()).unwrap();
    let options = QueryTypeOptions {
        search_path: vec![namespace],
        ..Default::default()
    };
    let nested = describe_query(
        &schema,
        "SELECT child.* FROM entry
         CROSS JOIN LATERAL unnest(entry.parents) AS parent_row
         CROSS JOIN LATERAL unnest(parent_row.children) AS child",
        &options,
    )
    .unwrap();
    let [column] = nested.columns.as_slice() else {
        panic!("expected one nested field, got {:?}", nested.columns);
    };
    assert_eq!(column.name, "id");
    assert_eq!(column.column_type, ColumnType::Integer(IntegerWidth::Big));

    let result = describe_query(&schema, "SELECT * FROM entry_flag()", &options).unwrap();
    let [column] = result.columns.as_slice() else {
        panic!("expected one routine field, got {:?}", result.columns);
    };
    assert_eq!(column.name, "flag");
    assert_eq!(column.column_type, ColumnType::Boolean);
}
