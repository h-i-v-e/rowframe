#![cfg(any(feature = "sqlite", all(feature = "postgres", unix)))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

#[cfg(all(feature = "postgres", unix))]
use rowframe::postgres::{
    EncodedParameter, Param, ParamType, ParameterBuffer, PostgresConnection, PostgresError,
    PostgresFormat, PostgresFormats, ToSql as PostgresToSql, types as pg_types,
};
#[cfg(feature = "sqlite")]
use rowframe::sqlite::{SqliteConnection, SqliteError, ToSql as SqliteToSql, Value, ValueType};
use rowframe::{Connection, Error, Response, Statement};

const INTEGER: i64 = -0x0102_0304_0506_0708;
const FLOAT: f64 = -13.25;
const TEXT: &str = "café";
const BLOB: &[u8] = b"\0\xff\x7f";

struct Label<'a>(&'a str);

#[cfg(all(feature = "postgres", unix))]
impl PostgresToSql for Label<'_> {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::text(ParamType::Text, Some(self.0)))
    }

    fn sql_type() -> ParamType {
        ParamType::Text
    }
}

#[cfg(feature = "sqlite")]
impl SqliteToSql for Label<'_> {
    fn to_sql(&self) -> Value<'_> {
        Value::Text(self.0)
    }
}

const COMMON_PARAM_SQL: &str = "SELECT $1, $2, $3, $4, $5, $6, $7, $8";
const NUMERIC_TEXT: &str = "0001.2500";

struct Id {
    #[cfg(all(feature = "postgres", unix))]
    value: u128,
    #[cfg(feature = "sqlite")]
    text: &'static str,
}

const ID: Id = Id {
    #[cfg(all(feature = "postgres", unix))]
    value: 0x00112233_4455_6677_8899_aabbccddeeff,
    #[cfg(feature = "sqlite")]
    text: "00112233-4455-6677-8899-aabbccddeeff",
};

#[cfg(all(feature = "postgres", unix))]
impl PostgresToSql for Id {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        out.write(&self.value.to_be_bytes())?;
        Ok(EncodedParameter::written(
            pg_types::Uuid,
            PostgresFormat::Binary,
        ))
    }

    fn sql_type() -> ParamType {
        pg_types::Uuid
    }
}

#[cfg(feature = "sqlite")]
impl SqliteToSql for Id {
    fn to_sql(&self) -> Value<'_> {
        Value::Text(self.text)
    }
}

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

fn check_results<'a, C: Connection>(
    connection: &mut C,
    value_sql: &str,
    [typed_params, empty_params, null_params]: [[&C::Parameter<'a>; 4]; 3],
    types: &[C::ParameterType; 4],
) {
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
    assert_rows(
        connection.query(value_sql, &typed_params).unwrap(),
        &[&typed],
    );

    assert_no_allocations("converting portable fields allocated", || {
        let response = connection.query(value_sql, &typed_params).unwrap();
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
        let mut statement = connection.prepare_typed(value_sql, types).unwrap();
        for (params, expected) in [
            (&typed_params, &typed),
            (&null_params, &null),
            (&empty_params, &empty),
            (&typed_params, &typed),
        ] {
            assert_rows(statement.query(params).unwrap(), &[expected]);
        }
    }

    assert!(connection.query("SELECT FROM", &[]).is_err());

    assert_rows(
        connection
            .query(
                "SELECT CAST(2 AS BIGINT) UNION ALL SELECT CAST(-1 AS BIGINT) ORDER BY 1",
                &[],
            )
            .unwrap(),
        &[
            &[Some(&(-1_i64).to_be_bytes())],
            &[Some(&2_i64.to_be_bytes())],
        ],
    );
    assert_rows(
        connection
            .query("SELECT CAST(1 AS BIGINT) WHERE 1 = 0", &[])
            .unwrap(),
        &[],
    );

    assert_rows(
        connection
            .query(
                "CREATE TEMP TABLE rowframe_recovery (value BIGINT NOT NULL)",
                &[],
            )
            .unwrap(),
        &[],
    );
    let mut statement = connection
        .prepare("INSERT INTO rowframe_recovery(value) VALUES ($1) RETURNING value")
        .unwrap();
    assert!(statement.query(&null_params[..1]).is_err());
    assert_rows(
        statement.query(&typed_params[..1]).unwrap(),
        &[&[Some(&integer_bytes)]],
    );
}

fn check_buffer_reuse<'a, C: Connection>(
    connection: &mut C,
    blob_sql: &str,
    payload: &[u8],
    parameter: &C::Parameter<'a>,
) {
    let params = [parameter];
    let field = [Some(payload)];
    let expected = &[field.as_slice()];

    assert_rows(connection.query(blob_sql, &params).unwrap(), expected);
    assert_no_allocations("repeated ad hoc query allocated", || {
        assert_rows(connection.query(blob_sql, &params).unwrap(), expected);
    });

    let mut statement = connection.prepare(blob_sql).unwrap();
    assert_rows(statement.query(&params).unwrap(), expected);
    assert_no_allocations("repeated prepared query allocated", || {
        assert_rows(statement.query(&params).unwrap(), expected);
    });
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_common_parameter_variants(connection: &mut PostgresConnection<'_>) {
    use PostgresFormat::{Binary, Text};

    let params: [&dyn PostgresToSql; 8] = [
        &-12_345_i16,
        &-123_456_789_i32,
        &1.25_f32,
        &true,
        &Param::Text(pg_types::Numeric, NUMERIC_TEXT),
        &BLOB,
        &Param::Null(pg_types::Uuid),
        &Param::Null(pg_types::Jsonb),
    ];
    let types = [
        ParamType::SmallInt,
        ParamType::Integer,
        ParamType::Real,
        ParamType::Boolean,
        pg_types::Numeric,
        ParamType::Blob,
        pg_types::Uuid,
        pg_types::Jsonb,
    ];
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
            .query_raw(COMMON_PARAM_SQL, &params, formats)
            .unwrap(),
        &[&expected],
    );
    let mut statement = connection
        .prepare_typed_raw(COMMON_PARAM_SQL, &types, formats)
        .unwrap();
    assert_rows(statement.query(&params).unwrap(), &[&expected]);
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_types(connection: &mut PostgresConnection<'_>) {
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
        pg_types::Numeric,
        pg_types::Uuid,
        pg_types::Jsonb,
        pg_types::TimestampTz,
        pg_types::IntegerArray,
        pg_types::IntegerRange,
    ];
    let formats = PostgresFormats::PerColumn(&[
        Binary, Text, Text, Binary, Binary, Text, Binary, Text, Binary,
    ]);
    let params = [
        Param::Binary(ParamType::Integer, &integer),
        Param::Text(pg_types::Numeric, numeric),
        Param::Binary(pg_types::Uuid, &uuid_bytes),
        Param::Text(pg_types::Jsonb, r#"{"ok":true}"#),
        Param::Text(pg_types::TimestampTz, "2000-01-01 00:00:01.234567+00"),
        Param::Binary(pg_types::IntegerArray, array.as_flattened()),
        Param::Text(pg_types::IntegerRange, "[1,3]"),
    ];
    let nulls = parameter_types.map(Param::Null);
    let params = params.each_ref().map(|param| param as &dyn PostgresToSql);
    let nulls = nulls.each_ref().map(|param| param as &dyn PostgresToSql);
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
        .prepare_typed_raw(sql, &parameter_types, formats)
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
fn check_postgres_fixed_width_types(connection: &mut PostgresConnection<'_>) {
    use PostgresFormat::{Binary, Text};

    let smallint = -12_345_i16;
    let integer = -123_456_789_i32;
    let real = 1.25_f32;
    let literal = 42_i32.to_be_bytes();
    let smallint_bytes = smallint.to_be_bytes();
    let integer_bytes = integer.to_be_bytes();
    let real_bytes = real.to_be_bytes();
    let mut params: [&dyn PostgresToSql; 4] = [&smallint, &integer, &real, &true];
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
            .prepare_typed_raw(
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
        let mut mismatched = params;
        mismatched[1] = &None::<i16>;
        assert!(matches!(
            statement.query(&mismatched),
            Err(Error::Postgres(PostgresError::ParameterType {
                parameter: 1,
                expected: ParamType::Integer,
                actual: ParamType::SmallInt,
            }))
        ));
        assert_rows(statement.query(&params).unwrap(), &[&expected]);
        params[3] = &false;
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
        .query("SELECT 42, 1.5::double precision", &[])
        .unwrap();
    let mut fields = response.rows().next().unwrap().fields();
    let integer = fields.next().unwrap().unwrap();
    assert_eq!(i64::try_from(integer).unwrap(), 42);
    let real = fields.next().unwrap().unwrap();
    assert_eq!(f64::try_from(real).unwrap(), 1.5);
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_specific_values(connection: &mut PostgresConnection<'_>) {
    let sql = "SELECT pg_typeof($1)::text, $1";
    let id_bytes = ID.value.to_be_bytes();
    let expected = &[&[Some(b"uuid".as_slice()), Some(id_bytes.as_slice())][..]];
    assert_rows(connection.query(sql, &[&ID]).unwrap(), expected);
    assert_no_allocations(
        "reusing a custom PostgreSQL parameter buffer allocated",
        || {
            assert_rows(connection.query(sql, &[&ID]).unwrap(), expected);
        },
    );
    assert_rows(
        connection.query(sql, &[&None::<Id>]).unwrap(),
        &[&[Some(b"uuid"), None]],
    );

    let response = connection.query("SELECT $1", &[&f64::NAN]).unwrap();
    let row = response.rows().next().unwrap();
    let field = row.fields().next().unwrap().unwrap();
    assert!(f64::try_from(field).unwrap().is_nan());

    assert_rows(
        connection
            .query("SELECT pg_typeof($1)::text, $1", &[&None::<Label<'_>>])
            .unwrap(),
        &[&[Some(b"text"), None]],
    );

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
        .prepare_typed_raw("SELECT $1", &[pg_types::AclItem], PostgresFormat::Text)
        .unwrap();
    let param = Param::Text(pg_types::AclItem, &text);
    assert_rows(
        statement.query(&[&param]).unwrap(),
        &[&[Some(text.as_bytes())]],
    );
    assert_rows(
        statement.query(&[&Param::Null(ParamType::Infer)]).unwrap(),
        &[&[None]],
    );
}

#[cfg(all(feature = "postgres", unix))]
fn check_postgres_raw_queries(connection: &mut PostgresConnection<'_>) {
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
    let response = connection
        .query("SELECT 'pg_temp.rowframe_composite'::regtype::oid", &[])
        .unwrap();
    let row = response.rows().next().unwrap();
    let oid = u32::try_from(row.fields().next().unwrap().unwrap()).unwrap();
    let composite = Param::Text(pg_types::from_oid(oid), "(rose,9)");
    assert_rows(
        connection
            .query_raw("SELECT $1", &[&composite], Text)
            .unwrap(),
        &[&[Some(b"(rose,9)")]],
    );

    let sql = "SELECT $1::integer, NULL::text, $2";
    let integer = (-42_i32).to_be_bytes();
    let bytes: &[u8] = b"\0\xff";
    let empty: &[u8] = b"";
    let params: [&dyn PostgresToSql; 2] = [&-42_i32, &bytes];
    let types = [ParamType::Infer, ParamType::Blob];
    let expected: [Option<&[u8]>; 3] = [Some(&integer), None, Some(bytes)];
    assert_rows(
        connection.query_raw(sql, &params, Binary).unwrap(),
        &[&expected],
    );

    let mut statement = connection.prepare_typed_raw(sql, &types, Binary).unwrap();
    assert_rows(statement.query(&params).unwrap(), &[&expected]);
    assert_rows(
        statement
            .query(&[&Param::Null(ParamType::Infer), &empty])
            .unwrap(),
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
    let mut connection = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    let label = Label(TEXT);
    check_results(
        &mut connection,
        "SELECT $1, $2, $3, $4",
        [
            [&INTEGER, &FLOAT, &label, &BLOB],
            [&Value::Null, &Value::Null, &"", &&b""[..]],
            [&Value::Null; 4],
        ],
        &[
            ValueType::Integer,
            ValueType::Real,
            ValueType::Text,
            ValueType::Blob,
        ],
    );
    assert_rows(
        connection.query("SELECT typeof(?1), ?1", &[&ID]).unwrap(),
        &[&[Some(b"text"), Some(ID.text.as_bytes())]],
    );
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_scalar_queries_copy_values_and_check_result_shape() {
    let mut buffer = Vec::new();
    let mut connection = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    let number: i64 = connection.query_scalar("SELECT ?1", &[&INTEGER]).unwrap();
    let fraction: f64 = connection.query_scalar("SELECT ?1", &[&FLOAT]).unwrap();
    assert_eq!((number, fraction), (INTEGER, FLOAT));

    assert_eq!(
        connection
            .query_scalar_optional::<Option<i64>>("SELECT NULL", &[])
            .unwrap(),
        Some(None)
    );
    assert_eq!(
        connection
            .query_scalar_optional::<Option<i64>>("SELECT NULL WHERE 0", &[])
            .unwrap(),
        None
    );
    assert!(matches!(
        connection.query_scalar::<i64>("SELECT 1 WHERE 0", &[]),
        Err(Error::NoRows)
    ));
    assert!(matches!(
        connection.query_scalar_optional::<i64>("SELECT 1 UNION ALL SELECT 2", &[]),
        Err(Error::TooManyRows)
    ));
    assert!(matches!(
        connection.query_scalar::<i64>("SELECT 1, 2", &[]),
        Err(Error::ColumnCount {
            expected: 1,
            actual: 2
        })
    ));
    assert!(matches!(
        connection.query_scalar::<i64>("SELECT NULL", &[]),
        Err(Error::NullField)
    ));

    let mut statement = connection.prepare("SELECT ?1 WHERE ?1 > 0").unwrap();
    assert_eq!(statement.query_scalar::<i64>(&[&3_i64]).unwrap(), 3);
    assert_eq!(
        statement.query_scalar_optional::<i64>(&[&0_i64]).unwrap(),
        None
    );
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_accepts_common_parameter_variants() {
    let mut buffer = Vec::new();
    let mut connection = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    for param in [&f32::NAN as &dyn SqliteToSql, &f64::NAN] {
        assert!(matches!(
            connection.query("SELECT $1", &[param]),
            Err(Error::InvalidInput(_))
        ));
    }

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

    let params: [&dyn SqliteToSql; 8] = [
        &-12_345_i16,
        &-123_456_789_i32,
        &1.25_f32,
        &true,
        &NUMERIC_TEXT,
        &BLOB,
        &Value::Null,
        &Value::Null,
    ];
    let types = [
        ValueType::Integer,
        ValueType::Integer,
        ValueType::Real,
        ValueType::Integer,
        ValueType::Text,
        ValueType::Blob,
        ValueType::Text,
        ValueType::Blob,
    ];
    assert_rows(
        connection.query(COMMON_PARAM_SQL, &params).unwrap(),
        &[&expected],
    );
    let mut statement = connection.prepare_typed(COMMON_PARAM_SQL, &types).unwrap();
    let mut mismatched = params;
    mismatched[0] = &"not an integer";
    assert!(matches!(
        statement.query(&mismatched),
        Err(Error::Sqlite(SqliteError::ParameterType {
            parameter: 0,
            expected: ValueType::Integer,
            actual: ValueType::Text,
        }))
    ));
    assert_rows(statement.query(&params).unwrap(), &[&expected]);
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_typed_response_borrows_and_replays_rows() {
    use rowframe::{FromRow, Row, RowSource};

    struct User<'row> {
        id: i64,
        name: Option<&'row str>,
    }

    impl FromRow for User<'_> {
        type Output<'row> = User<'row>;

        fn from_row<'row>(row: Row<'row>) -> Result<User<'row>, Error> {
            let mut fields = row.fields();
            Ok(User {
                id: fields
                    .next()
                    .ok_or(Error::Protocol("missing id"))??
                    .try_into()?,
                name: fields
                    .next()
                    .ok_or(Error::Protocol("missing name"))??
                    .try_into()?,
            })
        }
    }

    let mut buffer = Vec::new();
    let mut connection = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    let results = connection
        .query(
            "SELECT 42, 'Ada' UNION ALL SELECT NULL, 'bad' UNION ALL SELECT 43, NULL",
            &[],
        )
        .unwrap();
    let name = results
        .rows()
        .next()
        .unwrap()
        .fields()
        .nth(1)
        .unwrap()
        .unwrap();
    let address = name.as_bytes().unwrap().as_ptr();
    let results = results.into_typed::<User<'_>>();

    assert_no_allocations("typed row iteration allocated", || {
        let first = {
            let mut users = (&results).into_iter();
            let first = users.next().unwrap().unwrap();
            assert!(matches!(users.next(), Some(Err(Error::NullField))));
            let last = users.next().unwrap().unwrap();
            assert_eq!((last.id, last.name), (43, None));
            assert!(users.next().is_none());
            first
        };
        assert_eq!((first.id, first.name), (42, Some("Ada")));
        assert_eq!(first.name.unwrap().as_ptr(), address);
    });
    assert_eq!(results.rows().next().unwrap().unwrap().id, 42);
    assert_eq!(results.into_inner().rows().decode::<User<'_>>().count(), 3);
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_copies_each_value_using_its_storage_class() {
    let mut buffer = Vec::new();
    let mut connection = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    let response = connection
        .query(
            "SELECT 65536 UNION ALL SELECT 'hello' UNION ALL SELECT 1.5 UNION ALL SELECT NULL",
            &[],
        )
        .unwrap();
    let mut values = response
        .rows()
        .map(|row| row.fields().next().unwrap().unwrap());

    let integer = values.next().unwrap();
    assert_eq!(i64::try_from(integer).unwrap(), 65_536);
    assert!(matches!(
        i16::try_from(integer),
        Err(Error::DecodeField { target: "i16" })
    ));

    let text = values.next().unwrap();
    assert_eq!(<&str>::try_from(text).unwrap(), "hello");
    assert!(matches!(
        i64::try_from(text),
        Err(Error::DecodeField { target: "i64" })
    ));

    assert_eq!(f64::try_from(values.next().unwrap()).unwrap(), 1.5);
    assert_eq!(
        Option::<i64>::try_from(values.next().unwrap()).unwrap(),
        None
    );
    assert!(values.next().is_none());
}

#[cfg(feature = "sqlite")]
#[test]
fn sqlite_response_buffer_reuse() {
    let payload = vec![0xa5; 128 * 1024];
    let mut buffer = Vec::with_capacity(32);
    {
        let mut connection = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        check_buffer_reuse(&mut connection, "SELECT $1", &payload, &payload.as_slice());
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
        let mut connection =
            PostgresConnection::connect_unix(socket, &user, &database, &mut buffer).unwrap();
        let label = Label(TEXT);
        check_results(
            &mut connection,
            "SELECT CAST($1 AS BIGINT), CAST($2 AS DOUBLE PRECISION), \
             CAST($3 AS TEXT), CAST($4 AS BYTEA)",
            [
                [&INTEGER, &FLOAT, &label, &BLOB],
                [&None::<i64>, &None::<f64>, &"", &&b""[..]],
                [
                    &None::<i64>,
                    &None::<f64>,
                    &None::<Label<'_>>,
                    &None::<&[u8]>,
                ],
            ],
            &[
                ParamType::BigInt,
                ParamType::DoublePrecision,
                ParamType::Text,
                ParamType::Blob,
            ],
        );
        check_postgres_common_parameter_variants(&mut connection);
        check_postgres_types(&mut connection);
        check_postgres_fixed_width_types(&mut connection);
        check_postgres_specific_values(&mut connection);
        check_postgres_raw_queries(&mut connection);
        check_buffer_reuse(
            &mut connection,
            "SELECT CAST($1 AS BYTEA)",
            &payload,
            &payload.as_slice(),
        );
    }
    assert!(buffer.capacity() >= payload.len());
}
