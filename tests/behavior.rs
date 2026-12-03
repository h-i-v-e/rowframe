#![cfg(any(feature = "sqlite", all(feature = "postgres", unix)))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use rowframe::{ColumnType, Connection, Error, Param, ParamType, Response};
#[cfg(all(feature = "postgres", unix))]
use rowframe::{PostgresFormat, PostgresFormats};

const TYPES: [ColumnType; 4] = [
    ColumnType::I64,
    ColumnType::F64,
    ColumnType::Text,
    ColumnType::Blob,
];

const PARAM_TYPES: [ParamType; 4] = [
    ParamType::BigInt,
    ParamType::DoublePrecision,
    ParamType::Text,
    ParamType::Bytea,
];

const INTEGER: i64 = -0x0102_0304_0506_0708;
const FLOAT: f64 = -13.25;
const TEXT: &str = "café";
const BLOB: &[u8] = b"\0\xff\x7f";

const COMMON_PARAM_SQL: &str = "SELECT $1, $2, $3, $4, $5, $6, $7, $8";
const NUMERIC_TEXT: &str = "0001.2500";
const COMMON_PARAMS: [Param<'static>; 8] = [
    Param::I16(-12_345),
    Param::I32(-123_456_789),
    Param::F32(1.25),
    Param::Bool(true),
    Param::TypedText {
        ty: ParamType::Numeric,
        value: Some(NUMERIC_TEXT),
    },
    Param::TypedBinary {
        ty: ParamType::Bytea,
        value: Some(BLOB),
    },
    Param::TypedText {
        ty: ParamType::Uuid,
        value: None,
    },
    Param::TypedBinary {
        ty: ParamType::Jsonb,
        value: None,
    },
];
const COMMON_PARAM_TYPES: [ParamType; 8] = [
    ParamType::SmallInt,
    ParamType::Integer,
    ParamType::Real,
    ParamType::Boolean,
    ParamType::Numeric,
    ParamType::Bytea,
    ParamType::Uuid,
    ParamType::Jsonb,
];

thread_local! {
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

struct CountingAllocator;

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        // SAFETY: The caller supplies the layout required by GlobalAlloc.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        // SAFETY: The caller supplies the layout required by GlobalAlloc.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation();
        // SAFETY: The caller supplies the live pointer, original layout, and valid new size.
        unsafe { System.realloc(pointer, layout, new_size) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: The caller supplies the live pointer and the original layout.
        unsafe { System.dealloc(pointer, layout) }
    }
}

fn count_allocation() {
    let _ = ALLOCATIONS.try_with(|counter| {
        if let Some(count) = counter.get() {
            counter.set(Some(count.saturating_add(1)));
        }
    });
}

fn assert_no_allocations(description: &str, operation: impl FnOnce()) {
    ALLOCATIONS.set(Some(0));
    operation();
    assert_eq!(ALLOCATIONS.replace(None), Some(0), "{description}");
}

fn assert_rows(response: Response<'_>, expected: &[&[Option<&[u8]>]]) {
    let mut rows = response.rows();
    for expected_fields in expected {
        let row = rows.next().expect("missing row");
        let mut fields = row.fields();
        for expected_field in *expected_fields {
            assert_eq!(
                fields.next().expect("missing field").unwrap().as_bytes(),
                *expected_field
            );
        }
        assert!(fields.next().is_none());
    }
    assert!(rows.next().is_none());
}

fn check_results(connection: &mut Connection<'_>, value_sql: &str) {
    let integer_bytes = INTEGER.to_be_bytes();
    let float_bytes = FLOAT.to_be_bytes();
    let typed = [
        Some(integer_bytes.as_slice()),
        Some(float_bytes.as_slice()),
        Some(TEXT.as_bytes()),
        Some(BLOB),
    ];
    let empty = [None, None, Some(b"".as_slice()), Some(b"".as_slice())];
    let null = [None; 4];
    let typed_params = [
        Param::I64(INTEGER),
        Param::F64(FLOAT),
        Param::Text(TEXT),
        Param::Blob(BLOB),
    ];
    let empty_params = [Param::Null, Param::Null, Param::Text(""), Param::Blob(b"")];
    let null_params = [Param::Null, Param::Null, Param::Null, Param::Null];

    assert_rows(
        connection.query(value_sql, &typed_params, &TYPES).unwrap(),
        &[&typed],
    );

    assert_no_allocations("converting portable fields allocated", || {
        let response = connection.query(value_sql, &typed_params, &TYPES).unwrap();
        let row = response.rows().next().unwrap();
        let mut fields = row.fields();
        assert_eq!(
            i64::try_from(fields.next().unwrap().unwrap()).unwrap(),
            INTEGER
        );
        assert_eq!(
            f64::try_from(fields.next().unwrap().unwrap()).unwrap(),
            FLOAT
        );

        let text_field = fields.next().unwrap().unwrap();
        let text: &str = text_field.try_into().unwrap();
        assert_eq!(text, TEXT);
        assert_eq!(text.as_ptr(), text_field.as_bytes().unwrap().as_ptr());

        let blob_field = fields.next().unwrap().unwrap();
        let blob: &[u8] = blob_field.try_into().unwrap();
        assert_eq!(blob, BLOB);
        assert_eq!(blob.as_ptr(), blob_field.as_bytes().unwrap().as_ptr());
    });

    {
        let mut statement = connection.prepare(value_sql, &PARAM_TYPES, &TYPES).unwrap();
        let mut mismatched = typed_params;
        mismatched[0] = Param::I16(1);
        assert!(matches!(
            statement.query(&mismatched),
            Err(Error::ParameterType {
                parameter: 0,
                expected: ParamType::BigInt,
                actual: ParamType::SmallInt,
            })
        ));
        for (params, expected) in [
            (&typed_params, &typed),
            (&null_params, &null),
            (&empty_params, &empty),
            (&typed_params, &typed),
        ] {
            assert_rows(statement.query(params).unwrap(), &[expected]);
        }
    }

    assert!(connection.query("SELECT FROM", &[], &TYPES).is_err());

    assert_rows(
        connection
            .query(
                "SELECT CAST(2 AS BIGINT) UNION ALL SELECT CAST(-1 AS BIGINT) ORDER BY 1",
                &[],
                &[ColumnType::I64],
            )
            .unwrap(),
        &[
            &[Some(&(-1_i64).to_be_bytes())],
            &[Some(&2_i64.to_be_bytes())],
        ],
    );
    assert_rows(
        connection
            .query(
                "SELECT CAST(1 AS BIGINT) WHERE 1 = 0",
                &[],
                &[ColumnType::I64],
            )
            .unwrap(),
        &[],
    );

    assert_rows(
        connection
            .query(
                "CREATE TEMP TABLE rowframe_recovery (value BIGINT NOT NULL)",
                &[],
                &[],
            )
            .unwrap(),
        &[],
    );
    let mut statement = connection
        .prepare(
            "INSERT INTO rowframe_recovery(value) VALUES ($1) RETURNING value",
            &[ParamType::BigInt],
            &[ColumnType::I64],
        )
        .unwrap();
    assert!(statement.query(&[Param::Null]).is_err());
    assert_rows(
        statement.query(&[Param::I64(3)]).unwrap(),
        &[&[Some(&3_i64.to_be_bytes())]],
    );
}

fn check_buffer_reuse(connection: &mut Connection<'_>, blob_sql: &str, payload: &[u8]) {
    let types = [ColumnType::Blob];
    let params = [Param::Blob(payload)];
    let field = [Some(payload)];
    let expected = &[field.as_slice()];

    assert_rows(
        connection.query(blob_sql, &params, &types).unwrap(),
        expected,
    );
    assert_no_allocations("repeated ad hoc query allocated", || {
        assert_rows(
            connection.query(blob_sql, &params, &types).unwrap(),
            expected,
        );
    });

    let mut statement = connection
        .prepare(blob_sql, &[ParamType::Bytea], &types)
        .unwrap();
    assert_rows(statement.query(&params).unwrap(), expected);
    assert_no_allocations("repeated prepared query allocated", || {
        assert_rows(statement.query(&params).unwrap(), expected);
    });
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_common_parameter_variants(connection: &mut Connection<'_>) {
    use PostgresFormat::{Binary, Text};

    let formats = PostgresFormats::PerColumn(&[Text, Text, Text, Text, Text, Binary, Text, Text]);
    let expected: [Option<&[u8]>; 8] = [
        Some(b"-12345"),
        Some(b"-123456789"),
        Some(b"1.25"),
        Some(b"t"),
        Some(b"1.2500"),
        Some(BLOB),
        None,
        None,
    ];

    assert_rows(
        connection
            .query_raw(COMMON_PARAM_SQL, &COMMON_PARAMS, formats)
            .unwrap(),
        &[&expected],
    );
    let mut statement = connection
        .prepare_raw(COMMON_PARAM_SQL, &COMMON_PARAM_TYPES, formats)
        .unwrap();
    assert_rows(statement.query(&COMMON_PARAMS).unwrap(), &[&expected]);
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_types(connection: &mut Connection<'_>) {
    use PostgresFormat::{Binary, Text};

    let integer = (-1234567_i32).to_be_bytes();
    let numeric = "12345678901234567890.12345678901234567890";
    let uuid = 0x00112233_4455_6677_8899_aabbccddeeff_u128;
    let uuid_bytes = uuid.to_be_bytes();
    let timestamp = 1_234_567_i64.to_be_bytes();
    // One dimension with three entries and one NULL, followed by element lengths and data.
    let array = [1, 1, 23, 3, 1, 4, 1, -1, 4, -2].map(i32::to_be_bytes);
    // Inclusive lower bound, then the two length-prefixed bounds of the canonical [1,4).
    let range = b"\x02\0\0\0\x04\0\0\0\x01\0\0\0\x04\0\0\0\x04";

    let parameter_types = [
        ParamType::Integer,
        ParamType::Numeric,
        ParamType::Uuid,
        ParamType::Jsonb,
        ParamType::TimestampTz,
        ParamType::IntegerArray,
        ParamType::IntegerRange,
    ];
    let formats = PostgresFormats::PerColumn(&[
        Binary, Text, Text, Binary, Binary, Text, Binary, Text, Binary,
    ]);
    let params = [
        Param::TypedBinary {
            ty: ParamType::Integer,
            value: Some(&integer),
        },
        Param::TypedText {
            ty: ParamType::Numeric,
            value: Some(numeric),
        },
        Param::TypedBinary {
            ty: ParamType::Uuid,
            value: Some(&uuid_bytes),
        },
        Param::TypedText {
            ty: ParamType::Jsonb,
            value: Some(r#"{"ok":true}"#),
        },
        Param::TypedText {
            ty: ParamType::TimestampTz,
            value: Some("2000-01-01 00:00:01.234567+00"),
        },
        Param::TypedBinary {
            ty: ParamType::IntegerArray,
            value: Some(array.as_flattened()),
        },
        Param::TypedText {
            ty: ParamType::IntegerRange,
            value: Some("[1,3]"),
        },
    ];
    let nulls = params.map(|param| match param {
        Param::TypedBinary { ty, .. } => Param::TypedBinary { ty, value: None },
        Param::TypedText { ty, .. } => Param::TypedText { ty, value: None },
        _ => unreachable!("each parameter in this test has a native PostgreSQL type"),
    });
    let expected: [Option<&[u8]>; 9] = [
        Some(&integer),
        Some(numeric.as_bytes()),
        Some(b"00112233-4455-6677-8899-aabbccddeeff"),
        Some(b"\x01{\"ok\": true}"),
        Some(&timestamp),
        Some(b"{1,NULL,-2}"),
        Some(range),
        Some(b"uuid"),
        Some(&uuid_bytes),
    ];
    let expected_nulls: [Option<&[u8]>; 9] = [
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(b"uuid"),
        None,
    ];

    // The placeholders get their types from Parse, including when $3 is NULL.
    let sql = "SELECT $1, $2, $3, $4, $5, $6, $7, CAST(pg_typeof($3) AS TEXT), $3";
    assert_rows(
        connection.query_raw(sql, &params, formats).unwrap(),
        &[&expected],
    );
    assert_rows(
        connection.query_raw(sql, &nulls, formats).unwrap(),
        &[&expected_nulls],
    );
    assert_no_allocations("repeated native ad hoc query allocated", || {
        assert_rows(
            connection.query_raw(sql, &params, formats).unwrap(),
            &[&expected],
        );
    });

    let mut statement = connection
        .prepare_raw(sql, &parameter_types, formats)
        .unwrap();
    assert_rows(statement.query(&params).unwrap(), &[&expected]);
    assert_rows(statement.query(&nulls).unwrap(), &[&expected_nulls]);
    assert_no_allocations(
        "repeated native prepared query and conversions allocated",
        || {
            let response = statement.query(&params).unwrap();
            let row = response.rows().next().unwrap();
            let mut fields = row.fields();
            assert_eq!(
                u128::try_from(fields.nth(2).unwrap().unwrap()).unwrap(),
                uuid
            );
            assert_eq!(
                u128::try_from(fields.last().unwrap().unwrap()).unwrap(),
                uuid
            );
            assert_rows(response, &[&expected]);
        },
    );
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_fixed_width_types(connection: &mut Connection<'_>) {
    use PostgresFormat::{Binary, Text};

    let smallint = -12_345_i16;
    let integer = -123_456_789_i32;
    let real = 1.25_f32;
    let literal = 42_i32.to_be_bytes();
    let smallint_bytes = smallint.to_be_bytes();
    let integer_bytes = integer.to_be_bytes();
    let real_bytes = real.to_be_bytes();
    let mut params = [
        Param::I16(smallint),
        Param::I32(integer),
        Param::F32(real),
        Param::Bool(true),
    ];
    let mut expected: [Option<&[u8]>; 5] = [
        Some(&smallint_bytes),
        Some(&integer_bytes),
        Some(&real_bytes),
        Some(&[1]),
        Some(&literal),
    ];
    let sql = "SELECT $1, $2, $3, $4, 42";

    let response = connection.query_raw(sql, &params, Binary).unwrap();
    let row = response.rows().next().unwrap();
    assert!(bool::try_from(row.fields().nth(3).unwrap().unwrap()).unwrap());
    assert_rows(response, &[&expected]);
    {
        let mut statement = connection
            .prepare_raw(
                sql,
                &[
                    ParamType::SmallInt,
                    ParamType::Integer,
                    ParamType::Real,
                    ParamType::Boolean,
                ],
                Binary,
            )
            .unwrap();
        assert_rows(statement.query(&params).unwrap(), &[&expected]);
        params[3] = Param::Bool(false);
        expected[3] = Some(&[0]);
        assert_rows(statement.query(&params).unwrap(), &[&expected]);
    }

    let formats = PostgresFormats::PerColumn(&[Binary, Text, Binary, Text, Binary]);
    let response = connection.query_raw(sql, &params, formats).unwrap();
    let row = response.rows().next().unwrap();
    let mut fields = row.fields();
    assert_eq!(
        i64::try_from(fields.next().unwrap().unwrap()).unwrap(),
        i64::from(smallint)
    );
    let integer_field = fields.next().unwrap().unwrap();
    assert_eq!(i32::try_from(integer_field).unwrap(), integer);
    assert!(matches!(
        i16::try_from(integer_field),
        Err(Error::DecodeField { .. })
    ));
    assert_eq!(
        f32::try_from(fields.next().unwrap().unwrap()).unwrap(),
        real
    );
    assert!(!bool::try_from(fields.next().unwrap().unwrap()).unwrap());
    assert_eq!(i32::try_from(fields.next().unwrap().unwrap()).unwrap(), 42);

    let response = connection
        .query("SELECT 42", &[], &[ColumnType::I64])
        .unwrap();
    let row = response.rows().next().unwrap();
    assert!(matches!(
        row.fields().next(),
        Some(Err(Error::ColumnLength {
            column: 0,
            expected: 8,
            actual: 4,
        }))
    ));
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_specific_values(connection: &mut Connection<'_>) {
    let response = connection
        .query("SELECT $1", &[Param::F64(f64::NAN)], &[ColumnType::F64])
        .unwrap();
    let row = response.rows().next().unwrap();
    let field = row.fields().next().unwrap().unwrap();
    assert!(f64::try_from(field).unwrap().is_nan());

    // aclitem offers text input and output without binary wire functions.
    let sql = "SELECT pg_catalog.makeaclitem(0, CURRENT_USER::regrole::oid, 'SELECT', false)";
    let response = connection
        .query_raw(sql, &[], PostgresFormat::Text)
        .unwrap();
    let row = response.rows().next().unwrap();
    let field = row.fields().next().unwrap().unwrap();
    let text = <&str>::try_from(field).unwrap().to_owned();
    assert!(text.starts_with("=r/"));

    let mut statement = connection
        .prepare_raw("SELECT $1", &[ParamType::AclItem], PostgresFormat::Text)
        .unwrap();
    let param = Param::TypedText {
        ty: ParamType::AclItem,
        value: Some(&text),
    };
    assert_rows(
        statement.query(&[param]).unwrap(),
        &[&[Some(text.as_bytes())]],
    );
    assert_rows(statement.query(&[Param::Null]).unwrap(), &[&[None]]);
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_raw_queries(connection: &mut Connection<'_>) {
    use PostgresFormat::{Binary, Text};

    assert_rows(
        connection
            .query_raw("SELECT 42, NULL::text, ''::text", &[], Text)
            .unwrap(),
        &[&[Some(b"42"), None, Some(b"")]],
    );
    assert_rows(
        connection
            .query_raw("SELECT FROM generate_series(1, 2)", &[], Text)
            .unwrap(),
        &[&[], &[]],
    );

    // A temporary table creates a session-local composite type with an unknown OID.
    assert_rows(
        connection
            .query_raw(
                "CREATE TEMP TABLE rowframe_composite (label text, score integer)",
                &[],
                Text,
            )
            .unwrap(),
        &[],
    );
    assert_rows(
        connection
            .query_raw(
                "SELECT ROW('rose', 9)::pg_temp.rowframe_composite",
                &[],
                Text,
            )
            .unwrap(),
        &[&[Some(b"(rose,9)")]],
    );

    let sql = "SELECT $1::integer, NULL::text, $2";
    let integer = (-42_i32).to_be_bytes();
    let bytes = b"\0\xff";
    let params = [Param::I32(-42), Param::Blob(bytes)];
    let types = [ParamType::Infer, ParamType::Bytea];
    let expected: [Option<&[u8]>; 3] = [Some(&integer), None, Some(bytes)];
    assert_rows(
        connection.query_raw(sql, &params, Binary).unwrap(),
        &[&expected],
    );

    let mut statement = connection.prepare_raw(sql, &types, Binary).unwrap();
    assert_rows(statement.query(&params).unwrap(), &[&expected]);
    assert_rows(
        statement.query(&[Param::Null, Param::Blob(b"")]).unwrap(),
        &[&[None, None, Some(b"")]],
    );
    assert_no_allocations(
        "repeated raw prepared query and conversions allocated",
        || {
            let response = statement.query(&params).unwrap();
            let row = response.rows().next().unwrap();
            let mut fields = row.fields();
            let integer = fields.next().unwrap().unwrap();
            assert_eq!(Option::<i64>::try_from(integer).unwrap(), Some(-42));
            let null = fields.next().unwrap().unwrap();
            assert_eq!(Option::<&str>::try_from(null).unwrap(), None);
            assert!(matches!(<&str>::try_from(null), Err(Error::NullField)));
            assert_rows(response, &[&expected]);
        },
    );
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_results_and_error_recovery() {
    let mut buffer = Vec::new();
    let mut connection = Connection::sqlite(":memory:", &mut buffer).unwrap();
    check_results(&mut connection, "SELECT $1, $2, $3, $4");
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_accepts_common_parameter_variants() {
    let mut buffer = Vec::new();
    let mut connection = Connection::sqlite(":memory:", &mut buffer).unwrap();
    for param in [Param::F32(f32::NAN), Param::F64(f64::NAN)] {
        assert!(matches!(
            connection.query("SELECT $1", &[param], &[ColumnType::F64]),
            Err(Error::InvalidInput(_))
        ));
    }

    let columns = [
        ColumnType::I64,
        ColumnType::I64,
        ColumnType::F64,
        ColumnType::I64,
        ColumnType::Text,
        ColumnType::Blob,
        ColumnType::Text,
        ColumnType::Blob,
    ];
    let smallint_bytes = (-12_345_i64).to_be_bytes();
    let integer_bytes = (-123_456_789_i64).to_be_bytes();
    let float_bytes = 1.25_f64.to_be_bytes();
    let true_bytes = 1_i64.to_be_bytes();
    let expected: [Option<&[u8]>; 8] = [
        Some(&smallint_bytes),
        Some(&integer_bytes),
        Some(&float_bytes),
        Some(&true_bytes),
        Some(NUMERIC_TEXT.as_bytes()),
        Some(BLOB),
        None,
        None,
    ];

    assert_rows(
        connection
            .query(COMMON_PARAM_SQL, &COMMON_PARAMS, &columns)
            .unwrap(),
        &[&expected],
    );
    let mut statement = connection
        .prepare(COMMON_PARAM_SQL, &COMMON_PARAM_TYPES, &columns)
        .unwrap();
    assert_rows(statement.query(&COMMON_PARAMS).unwrap(), &[&expected]);
}

#[cfg(all(feature = "sqlite", feature = "postgres", unix))]
#[test]
fn sqlite_rejects_postgres_raw_queries() {
    let mut buffer = Vec::new();
    let mut connection = Connection::sqlite(":memory:", &mut buffer).unwrap();

    assert!(matches!(
        connection.query_raw("SELECT 1", &[], PostgresFormat::Text),
        Err(Error::Unsupported(_))
    ));
    assert!(matches!(
        connection.prepare_raw("SELECT 1", &[], PostgresFormat::Binary),
        Err(Error::Unsupported(_))
    ));
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_response_buffer_reuse() {
    let payload = vec![0xa5; 128 * 1024];
    let mut buffer = Vec::with_capacity(32);
    {
        let mut connection = Connection::sqlite(":memory:", &mut buffer).unwrap();
        check_buffer_reuse(&mut connection, "SELECT $1", &payload);
    }
    assert!(buffer.capacity() >= payload.len());
}

#[cfg(all(feature = "postgres", unix))]
#[test]
#[ignore = "requires ROWFRAME_PG_SOCKET (full Unix socket file path), ROWFRAME_PG_USER, and ROWFRAME_PG_DATABASE"]
fn postgres_results_and_buffer_reuse() {
    let socket = std::env::var_os("ROWFRAME_PG_SOCKET").expect("set ROWFRAME_PG_SOCKET");
    let user = std::env::var("ROWFRAME_PG_USER").expect("set ROWFRAME_PG_USER");
    let database = std::env::var("ROWFRAME_PG_DATABASE").expect("set ROWFRAME_PG_DATABASE");
    let payload = vec![0xa5; 128 * 1024];
    let mut buffer = Vec::with_capacity(32);
    {
        let mut connection = Connection::postgres(socket, &user, &database, &mut buffer).unwrap();
        check_results(
            &mut connection,
            "SELECT CAST($1 AS BIGINT), CAST($2 AS DOUBLE PRECISION), \
             CAST($3 AS TEXT), CAST($4 AS BYTEA)",
        );
        check_postgres_common_parameter_variants(&mut connection);
        check_postgres_types(&mut connection);
        check_postgres_fixed_width_types(&mut connection);
        check_postgres_specific_values(&mut connection);
        check_postgres_raw_queries(&mut connection);
        check_buffer_reuse(&mut connection, "SELECT CAST($1 AS BYTEA)", &payload);
    }
    assert!(buffer.capacity() >= payload.len());
}
