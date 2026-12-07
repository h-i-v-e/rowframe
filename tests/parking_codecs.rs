#![cfg(all(feature = "postgres-array", feature = "postgres-interval"))]

use std::env;

use rowframe::postgres::{
    AsyncPostgresConnection, EncodedParameter, ParamType, ParameterBuffer, PgArray,
    PgArrayDimension, PgInterval, PostgresCredentials, ToSql,
};
use rowframe::{Error, Field, FromSql};
use rowframe_query::query_row;
use tokio::runtime;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    AuthenticatedUser,
    PlatformAdmin,
}

impl Role {
    fn label(self) -> &'static str {
        match self {
            Self::AuthenticatedUser => "authenticated_user",
            Self::PlatformAdmin => "platform_admin",
        }
    }
}

impl<'row> FromSql<'row> for Role {
    fn from_sql(field: Field<'row>) -> Result<Self, Error> {
        match <&str>::from_sql(field)? {
            "authenticated_user" => Ok(Self::AuthenticatedUser),
            "platform_admin" => Ok(Self::PlatformAdmin),
            _ => Err(Error::DecodeField { target: "Role" }),
        }
    }
}

impl ToSql for Role {
    fn encode<'a>(&'a self, _: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        Ok(EncodedParameter::binary(
            ParamType::Infer,
            Some(self.label().as_bytes()),
        ))
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for Role {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.label())
    }
}

struct AccountRolesUpdate {
    id: i64,
    roles: Option<PgArray<Option<Role>>>,
    primary_role: Option<Role>,
}

#[query_row(
    schema = "tests/fixtures/parking_codecs_schema.sql",
    types("parking_codec_test.role_type" => Role),
    queries(
        held_by(id: i64) = "SELECT roles, primary_role FROM parking_codec_test.account WHERE id = $1",
        replace(id: i64, roles: PgArray<Role>) =
            "UPDATE parking_codec_test.account SET roles = $2 WHERE id = $1",
        update(values: &AccountRolesUpdate) = "UPDATE parking_codec_test.account
            SET roles = :roles, primary_role = :primary_role WHERE id = :id",
    ),
)]
#[derive(Debug, PartialEq, Eq)]
struct AccountRoles;

#[query_row(
    schema = "tests/fixtures/parking_codecs_schema.sql",
    queries(
        stored(id: i64) = "SELECT entervo_duration FROM parking_codec_test.parking_session WHERE id = $1",
        update_duration(id: i64, duration: Option<PgInterval>) =
            "UPDATE parking_codec_test.parking_session SET entervo_duration = $2 WHERE id = $1",
    ),
)]
struct ParkingSession;

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_generated_parking_role_array_and_interval_codecs() {
    runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let address = env::var("ROWFRAME_QUERY_TEST_PG_ADDR").unwrap();
            let password = env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok();
            let credentials = PostgresCredentials {
                user: "rowframe_query",
                database: "rowframe_query",
                password: password.as_deref().map(str::as_bytes),
            };
            let mut buffer = Vec::new();
            let mut db =
                AsyncPostgresConnection::connect_tcp(address.as_str(), credentials, &mut buffer)
                    .await
                    .unwrap();

            let _ = db.query("BEGIN", &[]).await.unwrap();
            let _ = db
                .query("SET LOCAL search_path = pg_catalog", &[])
                .await
                .unwrap();
            // The `_role_type` declaration forces PostgreSQL to use another name for the array.
            for statement in include_str!("fixtures/parking_codecs_schema.sql")
                .split_terminator(';')
                .map(str::trim)
                .filter(|statement| !statement.is_empty())
            {
                let _ = db.query(statement, &[]).await.unwrap();
            }
            let _ = db
                .query(
                    "INSERT INTO parking_codec_test.account (id) VALUES (1)",
                    &[],
                )
                .await
                .unwrap();
            let _ = db
                .query(
                    "INSERT INTO parking_codec_test.parking_session (id, entervo_duration)
                VALUES (1, INTERVAL '2 months -3 days 0.123456 seconds')",
                    &[],
                )
                .await
                .unwrap();

            AccountRoles::replace(&mut db, 1, PgArray::from(vec![Role::AuthenticatedUser]))
                .await
                .unwrap();
            assert_eq!(
                AccountRoles::held_by(&mut db, 1)
                    .await
                    .unwrap()
                    .unwrap()
                    .roles,
                Some(PgArray::from(vec![Some(Role::AuthenticatedUser)]))
            );

            let update = AccountRolesUpdate {
                id: 1,
                roles: Some(
                    PgArray::with_dimensions(
                        vec![PgArrayDimension {
                            len: 2,
                            lower_bound: -1,
                        }],
                        vec![Some(Role::PlatformAdmin), None],
                    )
                    .unwrap(),
                ),
                primary_role: Some(Role::PlatformAdmin),
            };
            assert_eq!(
                AccountRoles::update(&mut db, &update)
                    .await
                    .unwrap()
                    .rows_affected(),
                1
            );
            let stored = AccountRoles::held_by(&mut db, 1).await.unwrap().unwrap();
            assert_eq!(stored.roles, update.roles);
            assert_eq!(stored.primary_role, update.primary_role);

            AccountRoles::update(
                &mut db,
                &AccountRolesUpdate {
                    id: 1,
                    roles: None,
                    primary_role: None,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                AccountRoles::held_by(&mut db, 1).await.unwrap().unwrap(),
                AccountRoles {
                    roles: None,
                    primary_role: None,
                }
            );

            assert_eq!(
                ParkingSession::stored(&mut db, 1)
                    .await
                    .unwrap()
                    .unwrap()
                    .entervo_duration,
                Some(PgInterval::new(2, -3, 123_456))
            );
            for duration in [Some(PgInterval::new(-8, 9, -543_210)), None] {
                assert_eq!(
                    ParkingSession::update_duration(&mut db, 1, duration)
                        .await
                        .unwrap()
                        .rows_affected(),
                    1
                );
                assert_eq!(
                    ParkingSession::stored(&mut db, 1)
                        .await
                        .unwrap()
                        .unwrap()
                        .entervo_duration,
                    duration
                );
            }

            let _ = db.query("ROLLBACK", &[]).await.unwrap();
        });
}
