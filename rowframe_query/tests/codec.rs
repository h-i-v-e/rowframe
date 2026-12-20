use std::env;

use rowframe::postgres::{
    AsyncPostgresConnection, EncodedParameter, ParamType, ParameterBuffer, PostgresCredentials,
    ToSql,
};
use rowframe::{Error, Field, FromSql};
use rowframe_query::query_row;
use tokio::{net::TcpStream, runtime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BookingState {
    Provisional,
    Confirmed,
}

impl BookingState {
    fn label(self) -> &'static str {
        match self {
            Self::Provisional => "provisional",
            Self::Confirmed => "confirmed",
        }
    }
}

impl<'row> FromSql<'row> for BookingState {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        match <&str>::from_sql(field)? {
            "provisional" => Ok(Self::Provisional),
            "confirmed" => Ok(Self::Confirmed),
            _ => Err(Error::DecodeField {
                target: "BookingState",
            }),
        }
    }
}

impl ToSql for BookingState {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::text(ParamType::Infer, Some(self.label())))
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for BookingState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

struct BookingFilter {
    id: i64,
    state: Option<BookingState>,
}

#[query_row(
    schema = "tests/fixtures/booking_codec_schema.sql",
    types("app.booking_state" => BookingState),
    queries(
        insert(id: i64, state: Option<BookingState>) =
            "INSERT INTO app.booking (id, state) VALUES ($1, $2) RETURNING id, state",
        find(filter: &BookingFilter) = "SELECT id, state FROM app.booking
            WHERE id = :id AND (:state IS NULL OR state = :state)",
    ),
)]
#[derive(Debug, PartialEq, Eq)]
struct Booking;

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_generated_custom_enum_codec() {
    test_runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut db = connect(&mut buffer).await;

        let _ = db.query("BEGIN", &[]).await.unwrap();
        let _ = db
            .query("SET LOCAL search_path = pg_catalog", &[])
            .await
            .unwrap();
        // The fixture contains only standalone DDL statements, with no embedded semicolons.
        for sql in include_str!("fixtures/booking_codec_schema.sql")
            .split_terminator(';')
            .map(str::trim)
            .filter(|sql| !sql.is_empty())
        {
            let _ = db.query(sql, &[]).await.unwrap();
        }

        let expected = Booking {
            id: 7,
            state: Some(BookingState::Confirmed),
        };
        let inserted = Booking::insert(&mut db, expected.id, expected.state)
            .await
            .unwrap();
        assert_eq!(inserted.unwrap(), expected);

        for state in [expected.state, None] {
            let filter = BookingFilter {
                id: expected.id,
                state,
            };
            let found = Booking::find(&mut db, &filter).await.unwrap().unwrap();
            assert_eq!(found, expected);
        }

        let wrong = BookingFilter {
            id: expected.id,
            state: Some(BookingState::Provisional),
        };
        assert!(Booking::find(&mut db, &wrong).await.unwrap().is_none());

        let inserted = Booking::insert(&mut db, 42, None).await.unwrap();
        assert_eq!(
            inserted.unwrap(),
            Booking {
                id: 42,
                state: None,
            },
        );
        let _ = db.query("ROLLBACK", &[]).await.unwrap();
    });
}

fn test_runtime() -> runtime::Runtime {
    runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn connect(buffer: &mut Vec<u8>) -> AsyncPostgresConnection<'_, TcpStream> {
    let address = env::var("ROWFRAME_QUERY_TEST_PG_ADDR").expect("set ROWFRAME_QUERY_TEST_PG_ADDR");
    let password = env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: "rowframe_query",
        database: "rowframe_query",
        password: password.as_deref().map(str::as_bytes),
    };
    AsyncPostgresConnection::connect_tcp(address.as_str(), credentials, buffer)
        .await
        .unwrap()
}

#[test]
fn uuid_fields_follow_the_feature_and_respect_explicit_mappings() {
    #[query_row(
        schema = "tests/fixtures/builtin_codec_schema.sql",
        queries(load = "SELECT id FROM codec_values")
    )]
    struct Inferred;

    #[query_row(
        schema = "tests/fixtures/builtin_codec_schema.sql",
        types("uuid" => u128),
        queries(load = "SELECT id FROM codec_values"),
    )]
    struct Integer;

    #[cfg(feature = "uuid")]
    let id = rowframe::codec::Uuid::from_u128(42);
    #[cfg(not(feature = "uuid"))]
    let id = 42_u128;
    assert_eq!(Inferred { id }.id, id);
    assert_eq!(Integer { id: 42_u128 }.id, 42);
}

#[cfg(feature = "uuid")]
mod uuid_bindings {
    use rowframe::codec::Uuid;
    use rowframe_query::QueryExecutor;

    use super::{query_row, test_runtime};

    struct Filter {
        id: Option<Uuid>,
        enabled: bool,
    }

    #[query_row(
        schema = "tests/fixtures/builtin_codec_schema.sql",
        queries(
            load(filter: &Filter) = "SELECT id FROM codec_values
                WHERE (:id IS NULL OR id = :id) AND :enabled LIMIT 1",
            replace(old: Option<Uuid>, new: Uuid) = "UPDATE codec_values SET id = $2 WHERE id = $1",
        ),
    )]
    struct Record;

    #[query_row(
        schema = "tests/fixtures/builtin_codec_schema.sql",
        scalar,
        queries(
            optional(id: Option<Uuid>) -> one = "SELECT $1::uuid AS id",
            first -> one = "SELECT id FROM codec_values LIMIT 1",
        ),
    )]
    struct Id;

    async fn exercise(db: &mut impl QueryExecutor) {
        let old = Uuid::from_u128(1);
        let new = Uuid::from_u128(2);
        assert_eq!(Id::first(db).await.unwrap(), old);
        for id in [None, Some(old)] {
            assert_eq!(Id::optional(db, id).await.unwrap(), id);
        }
        assert_eq!(
            Record::replace(db, None, new)
                .await
                .unwrap()
                .rows_affected(),
            0
        );
        assert_eq!(
            Record::replace(db, Some(old), new)
                .await
                .unwrap()
                .rows_affected(),
            1
        );
        for id in [None, Some(new)] {
            let filter = Filter { id, enabled: true };
            assert_eq!(Record::load(db, &filter).await.unwrap().unwrap().id, new);
        }
        let filter = Filter {
            id: Some(old),
            enabled: true,
        };
        assert!(Record::load(db, &filter).await.unwrap().is_none());
    }

    #[test]
    #[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
    fn postgres_binds_native_uuid_in_named_and_positional_queries() {
        test_runtime().block_on(async {
            let mut buffer = Vec::new();
            let mut db = super::connect(&mut buffer).await;
            db.execute("CREATE TEMP TABLE codec_values (id UUID NOT NULL)", &[])
                .await
                .unwrap();
            db.execute(
                "INSERT INTO codec_values VALUES ('00000000-0000-0000-0000-000000000001')",
                &[],
            )
            .await
            .unwrap();
            exercise(&mut db).await;

            #[cfg(feature = "postgres-array")]
            {
                use rowframe::postgres::PgArray;

                #[query_row(
                    schema = "tests/fixtures/builtin_codec_schema.sql",
                    scalar,
                    queries(echo(ids: &[Option<Uuid>]) -> one = "SELECT $1::uuid[] AS ids"),
                )]
                struct Ids;

                let ids = [Some(Uuid::from_u128(42)), None];
                let result: Option<PgArray<Option<Uuid>>> = Ids::echo(&mut db, &ids).await.unwrap();
                assert_eq!(result.unwrap().elements(), ids);
            }
        });
    }
}

#[cfg(feature = "json")]
mod raw_json {
    use rowframe::codec::{JsonRawValue, JsonValue};
    use serde_json::value::RawValue;

    use super::{connect, query_row, test_runtime};

    const DOCUMENT: &str = r#"{"x":1, "x":2, "label":"a\u0000b"}"#;

    #[query_row(
        schema = "tests/fixtures/builtin_codec_schema.sql",
        required(document),
        queries(
            named(input: &Documents<'_>) =
                "SELECT :document::json AS document, :binary_document::jsonb AS binary_document LIMIT 1",
            positional(document: &RawValue, binary_document: Option<Box<JsonRawValue>>) =
                "SELECT $1::json AS document, $2 AS binary_document LIMIT 1",
        ),
    )]
    struct Documents;

    #[query_row(
        schema = "tests/fixtures/builtin_codec_schema.sql",
        owned,
        required(document, binary_document),
        queries(
            round_trip(document: &JsonValue, binary_document: &RawValue) =
                "SELECT $1::json AS document, $2 AS binary_document LIMIT 1",
        ),
    )]
    struct OwnedDocuments;

    #[test]
    fn generated_fields_use_raw_values() {
        let document: &RawValue = serde_json::from_str(DOCUMENT).unwrap();
        let row = Documents {
            document,
            binary_document: Some(RawValue::NULL),
        };
        assert_eq!(row.document.get(), DOCUMENT);
        assert_eq!(row.binary_document.unwrap().get(), "null");
        #[cfg(feature = "serde")]
        assert_eq!(
            serde_json::to_string(&row).unwrap(),
            format!(r#"{{"document":{DOCUMENT},"binary_document":null}}"#),
        );
    }

    #[test]
    #[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
    fn postgres_raw_json_borrows_or_owns_the_returned_text() {
        test_runtime().block_on(async {
            let mut buffer = Vec::<u8>::with_capacity(4096);
            let start = buffer.as_ptr().addr();
            let storage = start..start + buffer.capacity();
            let mut db = connect(&mut buffer).await;
            let input = Documents {
                document: serde_json::from_str(DOCUMENT).unwrap(),
                binary_document: None,
            };
            let result = Documents::named(&mut db, &input).await.unwrap().unwrap();
            let row = result.project().unwrap();
            assert_eq!(row.document.get(), DOCUMENT);
            assert!(storage.contains(&row.document.get().as_ptr().addr()));
            assert!(row.binary_document.is_none());

            let null = serde_json::from_str("null").unwrap();
            let result = Documents::positional(&mut db, input.document, Some(null))
                .await
                .unwrap()
                .unwrap();
            let row = result.project().unwrap();
            assert_eq!(row.document.get(), DOCUMENT);
            let binary: &RawValue = row.binary_document.unwrap();
            assert_eq!(binary.get(), "null");
            assert!(storage.contains(&binary.get().as_ptr().addr()));

            let owned =
                OwnedDocuments::round_trip(&mut db, &JsonValue::Bool(true), RawValue::FALSE)
                    .await
                    .unwrap()
                    .unwrap();
            drop(db);
            let document: Box<RawValue> = owned.document;
            assert_eq!(document.get(), "true");
            assert_eq!(owned.binary_document.get(), "false");
        });
    }

    #[cfg(feature = "postgres-array")]
    #[test]
    #[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
    fn postgres_scalar_json_arrays_borrow_nullable_elements() {
        use rowframe::postgres::PgArray;

        #[query_row(
            schema = "tests/fixtures/builtin_codec_schema.sql",
            scalar,
            queries(
                round_trip(values: &PgArray<Option<&RawValue>>) -> one = "SELECT $1::json[] AS docs",
                slice(values: &[JsonValue]) -> one = "SELECT $1::jsonb[] AS docs",
            ),
        )]
        struct JsonArrays;

        test_runtime().block_on(async {
            let mut buffer = Vec::new();
            let mut db = connect(&mut buffer).await;
            let values = PgArray::from(vec![Some(serde_json::from_str(DOCUMENT).unwrap()), None]);
            let result = JsonArrays::round_trip(&mut db, &values).await.unwrap();
            let array: PgArray<Option<&RawValue>> = result.project().unwrap().unwrap();
            assert_eq!(array.elements()[0].unwrap().get(), DOCUMENT);
            assert!(array.elements()[1].is_none());

            let result = JsonArrays::slice(&mut db, &[JsonValue::Bool(true)])
                .await
                .unwrap();
            let array: PgArray<Option<&RawValue>> = result.project().unwrap().unwrap();
            assert_eq!(array.elements()[0].unwrap().get(), "true");
        });
    }
}

#[cfg(all(
    feature = "uuid",
    feature = "chrono",
    feature = "decimal",
    feature = "json",
    feature = "postgres-array",
))]
mod builtins {
    use rowframe::codec::{DateTime, Decimal, FixedOffset, JsonValue, NaiveDate, NaiveTime, Uuid};
    use rowframe::postgres::PgArray;
    use serde_json::json;

    use super::{connect, query_row, test_runtime};

    #[query_row(
        schema = "tests/fixtures/builtin_codec_schema.sql",
        types("json" => JsonValue, "jsonb" => JsonValue),
        queries(
            insert(values: &CodecValues) = "INSERT INTO codec_values
                (id, signed_on, starts_at, local_timestamp, instant, amount,
                 document, binary_document, numbers, dates, times, local_timestamps, instants, amounts)
                VALUES (:id, :signed_on, :starts_at, :local_timestamp, :instant,
                        :amount, :document, :binary_document, :numbers,
                        :dates, :times, :local_timestamps, :instants, :amounts)
                RETURNING id, signed_on, starts_at, local_timestamp, instant, amount,
                          document, binary_document, numbers, dates, times,
                          local_timestamps, instants, amounts",
        ),
    )]
    #[derive(Debug, PartialEq, Eq)]
    struct CodecValues;

    struct TimeFilter {
        at: Option<DateTime<FixedOffset>>,
    }

    #[query_row(
        schema = "tests/fixtures/builtin_codec_schema.sql",
        queries(
            after(filter: &TimeFilter) = "SELECT instant FROM codec_values WHERE instant >= :at",
            at(times: &PgArray<DateTime<FixedOffset>>) =
                "SELECT instant FROM codec_values WHERE instant = ANY($1)",
        ),
    )]
    struct InstantRow;

    #[test]
    #[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
    fn postgres_generated_builtin_codecs() {
        test_runtime().block_on(async {
            let mut buffer = Vec::new();
            let mut db = connect(&mut buffer).await;
            let schema = include_str!("fixtures/builtin_codec_schema.sql").replacen(
                "CREATE TABLE",
                "CREATE TEMP TABLE",
                1,
            );
            let _ = db.query(&schema, &[]).await.unwrap();

            let signed_on = NaiveDate::from_ymd_opt(1999, 12, 31).unwrap();
            let starts_at = NaiveTime::from_hms_micro_opt(23, 59, 58, 123_456).unwrap();
            let local_timestamp = signed_on.and_time(starts_at);
            let instant = DateTime::parse_from_rfc3339("1999-12-31T23:59:12.654321-05:00")
                .unwrap()
                .to_utc();
            let amount = Decimal::from_str_exact("-98765432109876543210.12345670").unwrap();
            let mut expected = CodecValues {
                id: Uuid::parse_str("6d6aed93-d122-4066-b88a-2ac18a0d97be").unwrap(),
                signed_on,
                starts_at: Some(starts_at),
                local_timestamp,
                instant,
                amount: Some(amount),
                // JSON accepts this escaped NUL, while JSONB rejects it.
                document: json!({"label": "line\0break"}),
                binary_document: json!({"flags": [true, null], "amount": 123}),
                numbers: PgArray::from(vec![Some(1), None, Some(-3)]),
                dates: PgArray::from(vec![Some(signed_on), None]),
                times: PgArray::from(vec![Some(starts_at), None]),
                local_timestamps: PgArray::from(vec![Some(local_timestamp), None]),
                instants: PgArray::from(vec![Some(instant), None]),
                amounts: Some(PgArray::from(vec![Some(amount), None])),
            };

            {
                // A normal clock can have more precision than the result. This local
                // timestamp precedes the PostgreSQL epoch, so it truncates upward.
                let time = NaiveTime::from_hms_nano_opt(23, 59, 58, 123_456_789).unwrap();
                let local = signed_on
                    .and_time(NaiveTime::from_hms_nano_opt(23, 59, 58, 123_455_999).unwrap());
                let utc = DateTime::parse_from_rfc3339("2000-01-01T04:59:12.654321789Z")
                    .unwrap()
                    .to_utc();
                expected.starts_at = Some(time);
                expected.local_timestamp = local;
                expected.instant = utc;
                expected.instants = PgArray::from(vec![Some(utc), None]);
                let inserted = CodecValues::insert(&mut db, &expected).await.unwrap();
                expected.starts_at = Some(starts_at);
                expected.local_timestamp = local_timestamp;
                expected.instant = instant;
                expected.instants = PgArray::from(vec![Some(instant), None]);
                let row = inserted.as_ref().unwrap();
                assert_eq!(row.amount.unwrap().scale(), amount.scale());
                assert_eq!(row, &expected);

                #[cfg(feature = "serde")]
                {
                    let row = serde_json::to_value(inserted).unwrap();
                    assert_eq!(row["signed_on"], json!("1999-12-31"));
                    assert_eq!(row["starts_at"], json!("23:59:58.123456"));
                    assert_eq!(row["local_timestamp"], json!("1999-12-31T23:59:58.123456"));
                    assert_eq!(row["instant"], json!("2000-01-01T04:59:12.654321Z"));
                    assert_eq!(row["amount"], json!("-98765432109876543210.12345670"));
                    for (array, value) in [
                        ("dates", "signed_on"),
                        ("times", "starts_at"),
                        ("local_timestamps", "local_timestamp"),
                        ("instants", "instant"),
                        ("amounts", "amount"),
                    ] {
                        assert_eq!(row[array], json!([row[value], null]));
                    }
                }
            }

            let at = DateTime::parse_from_rfc3339("1999-12-31T23:59:12.654321789-05:00").unwrap();
            let rows = InstantRow::after(&mut db, &TimeFilter { at: Some(at) })
                .await
                .unwrap();
            assert_eq!(rows.rows().next().unwrap().unwrap().instant, instant);
            let rows = InstantRow::at(&mut db, &PgArray::from(vec![at]))
                .await
                .unwrap();
            assert_eq!(rows.rows().next().unwrap().unwrap().instant, instant);

            expected.starts_at = None;
            expected.amount = None;
            expected.amounts = None;
            let inserted = CodecValues::insert(&mut db, &expected).await.unwrap();
            assert_eq!(inserted.unwrap(), expected);
        });
    }
}

#[cfg(feature = "postgres-array")]
mod mapped_arrays {
    use rowframe::postgres::PgArray;

    use super::{
        EncodedParameter, Error, Field, FromSql, ParamType, ParameterBuffer, ToSql, connect,
        query_row, test_runtime,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct RoleLabel<'row>(&'row str);

    #[cfg(feature = "serde")]
    impl serde::Serialize for RoleLabel<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.serialize_str(self.0)
        }
    }

    impl<'row> FromSql<'row> for RoleLabel<'row> {
        fn from_sql(field: Field<'row>) -> Result<Self, Error> {
            <&str>::from_sql(field).map(Self)
        }

        fn from_sql_typed(field: Field<'row>, postgres_type: &str) -> Result<Self, Error> {
            if postgres_type != r#""Array.Codecs"."Role Type""# {
                return Err(Error::Protocol("missing qualified enum type metadata"));
            }
            Self::from_sql(field)
        }
    }

    impl ToSql for RoleLabel<'_> {
        fn encode<'a>(
            &'a self,
            _: &mut ParameterBuffer<'_>,
        ) -> Result<EncodedParameter<'a>, Error> {
            Ok(EncodedParameter::binary(
                ParamType::Infer,
                Some(self.0.as_bytes()),
            ))
        }
    }

    struct RoleArguments<'value> {
        role: RoleLabel<'value>,
        roles: PgArray<Option<RoleLabel<'value>>>,
        backup: Option<PgArray<RoleLabel<'value>>>,
    }

    #[query_row(
        schema = "tests/fixtures/enum_array_codec_schema.sql",
        types(r#""Array.Codecs"."Role Type""# => RoleLabel<'_>),
        queries(
            positional(roles: PgArray<RoleLabel<'_>>, role: RoleLabel<'_>, backup: Option<&PgArray<RoleLabel<'_>>>) =
                "SELECT $2 AS role, $1 AS roles, $3 AS backup LIMIT 1",
            named(values: &RoleArguments<'_>) = r#"
                SELECT :role::"Array.Codecs"."Role Type" AS role,
                       :roles::"Array.Codecs"."Role Type"[] AS roles,
                       :backup::"Array.Codecs"."Role Type"[] AS backup
                LIMIT 1"#,
        ),
    )]
    struct Roles;

    #[test]
    #[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
    fn postgres_generated_mapped_enum_arrays() {
        test_runtime().block_on(async {
            let mut buffer = Vec::new();
            let mut db = connect(&mut buffer).await;
            let _ = db.query("BEGIN", &[]).await.unwrap();
            let _ = db
                .query("SET LOCAL search_path = pg_catalog", &[])
                .await
                .unwrap();
            for sql in include_str!("fixtures/enum_array_codec_schema.sql")
                .split_terminator(';')
                .map(str::trim)
                .filter(|sql| !sql.is_empty())
            {
                let _ = db.query(sql, &[]).await.unwrap();
            }

            let viewer = RoleLabel("viewer");
            let editor = RoleLabel(r#"editor, "lead""#);
            let backup = PgArray::from(vec![viewer]);
            let result = Roles::positional(
                &mut db,
                PgArray::from(vec![editor, viewer]),
                viewer,
                Some(&backup),
            )
            .await
            .unwrap()
            .unwrap();
            let row = result.project().unwrap();
            assert_eq!(row.role, Some(viewer));
            assert_eq!(row.roles.unwrap().elements(), &[Some(editor), Some(viewer)]);
            assert_eq!(row.backup.unwrap().elements(), &[Some(viewer)]);
            drop(result);

            let values = RoleArguments {
                role: editor,
                roles: PgArray::from(vec![Some(viewer), None, Some(editor)]),
                backup: None,
            };
            let result = Roles::named(&mut db, &values).await.unwrap().unwrap();
            let row = result.project().unwrap();
            assert_eq!(row.role, Some(editor));
            assert_eq!(row.roles.unwrap(), values.roles);
            assert!(row.backup.is_none());
            drop(result);

            let _ = db.query("ROLLBACK", &[]).await.unwrap();
        });
    }
}
