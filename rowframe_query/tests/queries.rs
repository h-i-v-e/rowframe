use std::env;

use rowframe::RowSource;
use rowframe::postgres::{
    AsyncPostgresConnection, BufferPool, PooledPostgresConnection, PostgresCredentials,
};
use rowframe_query::{Error, FromRow, query_row};
use tokio::runtime::{Builder, Runtime};

#[query_row(
    schema = "tests/fixtures/schema.sql",
    queries(
        all = "SELECT id, email, display_name FROM account ORDER BY id",
        by_id(id: i64) = file("tests/fixtures/by_id.sql"),
        joined_by_id(id: i64) = "SELECT a.id, a.email, matched.display_name
            FROM account a LEFT JOIN account matched
                ON matched.id = a.id AND matched.email = 'missing@example.test'
            WHERE a.id = $1",
        joined_with_fanout(id: i64, other_id: i64) = "SELECT a.id, a.email, matched.display_name
            FROM account a JOIN account matched ON matched.id = a.id OR matched.id = $2
            WHERE a.id = $1 ORDER BY matched.id",
        by_email_and_id(id: i64, email: &str) =
            "SELECT id, email, display_name FROM account WHERE email = $2 AND id = $1",
    ),
)]
#[derive(Debug, PartialEq, Eq)]
struct Account;

#[query_row(
    schema = "tests/fixtures/schema.sql",
    owned,
    queries(by_id(id: i64) = file("tests/fixtures/by_id.sql")),
)]
#[derive(Debug, PartialEq, Eq)]
struct OwnedAccount;

const ADA: Account<'static> = Account {
    id: 7,
    email: "ada@example.test",
    display_name: None,
};
const GRACE: Account<'static> = Account {
    id: 42,
    email: "grace@example.test",
    display_name: Some("Grace"),
};
const POSTGRES_TABLE: &str =
    "CREATE TEMP TABLE account (id BIGINT PRIMARY KEY, email TEXT NOT NULL, display_name TEXT)";
const INSERT_ACCOUNTS: &str =
    "INSERT INTO account VALUES (7, 'ada@example.test', NULL), (42, 'grace@example.test', 'Grace')";

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_generated_queries_borrow_rows_and_detach_pooled_results() {
    #[derive(Debug, PartialEq, Eq, FromRow)]
    struct AccountFields<'row> {
        id: i64,
        email: &'row str,
        display_name: Option<&'row str>,
    }

    fn require_send<T: Send>(value: T) -> T {
        value
    }

    let address = env::var("ROWFRAME_QUERY_TEST_PG_ADDR").expect("set ROWFRAME_QUERY_TEST_PG_ADDR");
    let password = env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: "rowframe_query",
        database: "rowframe_query",
        password: password.as_deref().map(str::as_bytes),
    };
    runtime().block_on(async {
        let mut buffer = Vec::<u8>::with_capacity(8192);
        let start = buffer.as_ptr().addr();
        let storage = start..start + buffer.capacity();
        let mut direct =
            AsyncPostgresConnection::connect_tcp(address.as_str(), credentials, &mut buffer)
                .await
                .unwrap();
        let _ = direct.query(POSTGRES_TABLE, &[]).await.unwrap();
        let _ = direct.query(INSERT_ACCOUNTS, &[]).await.unwrap();
        let accounts = require_send(Account::all(&mut direct)).await.unwrap();
        let mut rows = accounts.rows();
        let first = rows.next().unwrap().unwrap();
        assert_eq!(first, ADA);
        assert!(storage.contains(&first.email.as_ptr().addr()));
        assert_eq!(rows.next().unwrap().unwrap(), GRACE);
        assert!(rows.next().is_none());

        let matched = {
            let email = *b"grace@example.test";
            let email = std::str::from_utf8(&email).unwrap();
            Account::by_email_and_id(&mut direct, 42, email)
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(matched.project().unwrap(), GRACE);
        let joined = Account::joined_by_id(&mut direct, 42)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            joined.project().unwrap(),
            Account {
                display_name: None,
                ..GRACE
            }
        );
        assert!(
            Account::joined_by_id(&mut direct, 100)
                .await
                .unwrap()
                .is_none()
        );

        let fanout = Account::joined_with_fanout(&mut direct, 42, 7)
            .await
            .unwrap();
        let mut rows = fanout.rows();
        assert_eq!(
            rows.next().unwrap().unwrap(),
            Account {
                display_name: None,
                ..GRACE
            }
        );
        assert_eq!(rows.next().unwrap().unwrap(), GRACE);
        assert!(rows.next().is_none());

        let owned: Option<OwnedAccount> = OwnedAccount::by_id(&mut direct, 7).await.unwrap();
        assert!(Account::by_id(&mut direct, 100).await.unwrap().is_none());
        assert!(
            OwnedAccount::by_id(&mut direct, 100)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            owned.unwrap(),
            OwnedAccount {
                id: 7,
                email: "ada@example.test".into(),
                display_name: None
            },
        );
        assert_eq!(
            OwnedAccount::by_id(&mut direct, 42).await.unwrap().unwrap(),
            OwnedAccount {
                id: 42,
                email: "grace@example.test".into(),
                display_name: Some("Grace".into()),
            },
        );

        let mut pooled = PooledPostgresConnection::connect_tcp(
            address.as_str(),
            credentials,
            BufferPool::new(2, 8192),
        )
        .await
        .unwrap();
        let _ = pooled.query(POSTGRES_TABLE, &[]).await.unwrap();
        let _ = pooled.query(INSERT_ACCOUNTS, &[]).await.unwrap();
        let first = Account::by_id(&mut pooled, 7).await.unwrap().unwrap();
        let first_email = first.project().unwrap().email;
        let owned = OwnedAccount::by_id(&mut pooled, 42).await.unwrap().unwrap();
        assert!(
            OwnedAccount::by_id(&mut pooled, 100)
                .await
                .unwrap()
                .is_none()
        );
        let second = Account::by_id(&mut pooled, 42).await.unwrap().unwrap();
        drop(pooled);

        assert_eq!(first_email, ADA.email);
        assert_eq!(owned.email, GRACE.email);
        assert_eq!(first.project().unwrap(), ADA);
        assert_eq!(second.project().unwrap(), GRACE);

        {
            let raw = direct
                .query(
                    "SELECT id, email, display_name FROM account ORDER BY id",
                    &[],
                )
                .await
                .unwrap()
                .into_typed::<AccountFields>();
            assert_eq!(
                raw.rows().next().unwrap().unwrap(),
                AccountFields {
                    id: 7,
                    email: "ada@example.test",
                    display_name: None,
                }
            );
        }

        // A width mismatch should be reported before decoding the NULL id.
        for (sql, actual) in [
            ("SELECT NULL::bigint, 'short'", 2),
            ("SELECT NULL::bigint, 'wide', NULL::text, 4, 5", 5),
        ] {
            let raw = direct.query(sql, &[]).await.unwrap();
            assert!(matches!(
                AccountFields::from_row(raw.rows().next().unwrap()),
                Err(Error::ColumnCount { expected: 3, actual: n }) if n == actual
            ));
            assert!(matches!(
                Account::from_row(raw.rows().next().unwrap()),
                Err(Error::ColumnCount { expected: 3, actual: n }) if n == actual
            ));
        }

        // A deployed table can differ from the DDL used to generate the method.
        let _ = direct
            .query("ALTER TABLE account DROP CONSTRAINT account_pkey", &[])
            .await
            .unwrap();
        let _ = direct
            .query(
                "INSERT INTO account VALUES (7, 'duplicate@example.test', NULL)",
                &[],
            )
            .await
            .unwrap();
        assert!(matches!(
            Account::by_id(&mut direct, 7).await,
            Err(Error::TooManyRows)
        ));
        assert!(matches!(
            OwnedAccount::by_id(&mut direct, 7).await,
            Err(Error::TooManyRows)
        ));
    });
}

fn runtime() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

#[cfg(feature = "postgres-config")]
#[test]
fn connection_options_are_available_through_the_query_crate() {
    use rowframe_query::rowframe::postgres::PostgresConnectionOptions;

    let options: PostgresConnectionOptions = "postgresql://reader@db.example.test:5433/app"
        .parse()
        .unwrap();
    assert_eq!(options.port, 5433);
    assert_eq!(options.database.as_deref(), Some("app"));
}
