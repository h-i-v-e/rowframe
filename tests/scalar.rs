use std::{env, ops::Range};

use rowframe::postgres::{AsyncPostgresConnection, PostgresCredentials};
use rowframe_query::{Error, QueryExecutor, query_row};

#[query_row(
    scalar,
    schema = "tests/fixtures/schema.sql",
    queries(
        ids = "SELECT id AS \"account id\" FROM account ORDER BY id DESC",
        id(id: i64) = "SELECT id FROM account WHERE id = $1",
        required_id(id: i64) -> one = "SELECT id FROM account WHERE id = $1",
        max_before(id: i64) -> one = "SELECT MAX(id) AS max_id FROM account WHERE id < $1",
        only_id -> optional = "SELECT id FROM account",
        emails(id: i64) -> many = "SELECT email FROM account WHERE id = $1",
        email(id: i64) -> one = "SELECT email FROM account WHERE id = $1",
        display_name(id: i64) = "SELECT display_name FROM account WHERE id = $1",
        drifted = "SELECT id FROM account LIMIT 1",
    ),
    sqlite_queries(
        drifted = "SELECT id, email FROM account LIMIT 1",
    ),
)]
pub struct AccountScalars;

#[query_row(
    scalar,
    owned,
    schema = "tests/fixtures/schema.sql",
    queries(display_name(id: i64) = "SELECT display_name FROM account WHERE id = $1"),
)]
pub struct OwnedScalars;

const SCHEMA: &str = include_str!("fixtures/schema.sql");
const ACCOUNTS: &str = "INSERT INTO account VALUES
    (7, 'ada@example.test', NULL), (42, 'grace@example.test', 'Grace')";

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_scalar_queries() {
    let addr = env::var("ROWFRAME_QUERY_TEST_PG_ADDR").expect("set ROWFRAME_QUERY_TEST_PG_ADDR");
    let password = env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: "rowframe_query",
        database: "rowframe_query",
        password: password.as_deref().map(str::as_bytes),
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut buffer = Vec::with_capacity(4096);
            let storage = address_range(&buffer);
            let mut connection =
                AsyncPostgresConnection::connect_tcp(&addr, credentials, &mut buffer)
                    .await
                    .unwrap();
            let schema = SCHEMA.replacen("CREATE TABLE", "CREATE TEMP TABLE", 1);
            connection.query(&schema, &[]).await.unwrap();
            connection.query(ACCOUNTS, &[]).await.unwrap();
            check_scalars(&mut connection, storage).await;
        });
}

#[cfg(feature = "sqlite-test")]
#[test]
fn sqlite_scalar_queries_and_projection_width() {
    use rowframe::{Connection, sqlite::SqliteConnection};

    let mut buffer = Vec::with_capacity(4096);
    let storage = address_range(&buffer);
    let mut connection = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    connection.query(SCHEMA, &[]).unwrap();
    connection.query(ACCOUNTS, &[]).unwrap();

    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            check_scalars(&mut connection, storage).await;
            assert!(matches!(
                AccountScalars::drifted(&mut connection).await,
                Err(Error::ColumnCount {
                    expected: 1,
                    actual: 2
                })
            ));
        });
}

fn address_range(buffer: &Vec<u8>) -> Range<usize> {
    let start = buffer.as_ptr().addr();
    start..start + buffer.capacity()
}

async fn check_scalars(connection: &mut impl QueryExecutor, storage: Range<usize>) {
    let ids = AccountScalars::ids(connection).await.unwrap();
    assert_eq!(
        ids.rows().collect::<Result<Vec<i64>, _>>().unwrap(),
        [42, 7]
    );
    #[cfg(feature = "serde")]
    assert_eq!(serde_json::to_string(&ids).unwrap(), "[42,7]");
    drop(ids);

    let id: Option<i64> = AccountScalars::id(connection, 7).await.unwrap();
    assert_eq!(id, Some(7));
    assert_eq!(AccountScalars::id(connection, 100).await.unwrap(), None);
    assert_eq!(AccountScalars::required_id(connection, 7).await.unwrap(), 7);
    assert!(matches!(
        AccountScalars::required_id(connection, 100).await,
        Err(Error::NoRows)
    ));
    assert!(matches!(
        AccountScalars::only_id(connection).await,
        Err(Error::TooManyRows)
    ));
    assert_eq!(
        AccountScalars::max_before(connection, 7).await.unwrap(),
        None
    );
    assert_eq!(
        AccountScalars::max_before(connection, 50).await.unwrap(),
        Some(42)
    );

    let emails = AccountScalars::emails(connection, 7).await.unwrap();
    assert_eq!(emails.rows().next().unwrap().unwrap(), "ada@example.test");
    drop(emails);
    let row = AccountScalars::email(connection, 7).await.unwrap();
    let email = row.project().unwrap();
    assert_eq!(email, "ada@example.test");
    assert!(storage.contains(&email.as_ptr().addr()));
    #[cfg(feature = "serde")]
    assert_eq!(serde_json::to_string(&row).unwrap(), "\"ada@example.test\"");
    drop(row);
    let nullable = AccountScalars::display_name(connection, 7)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(nullable.project().unwrap(), None);
    drop(nullable);
    assert!(
        AccountScalars::display_name(connection, 100)
            .await
            .unwrap()
            .is_none()
    );

    let null: Option<Option<String>> = OwnedScalars::display_name(connection, 7).await.unwrap();
    let absent: Option<Option<String>> = OwnedScalars::display_name(connection, 100).await.unwrap();
    let present = OwnedScalars::display_name(connection, 42).await.unwrap();
    assert_eq!(null, Some(None));
    assert_eq!(absent, None);
    assert_eq!(present, Some(Some("Grace".into())));
}
