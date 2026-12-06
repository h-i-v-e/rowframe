use std::env;

use rowframe::postgres::{
    AsyncPostgresConnection, BufferPool, PooledPostgresConnection, PostgresCredentials,
};
use rowframe_query::query_row;
use tokio::runtime::{Builder, Runtime};

#[query_row(
    schema = "tests/fixtures/schema.sql",
    queries(
        all = "SELECT id, email, display_name FROM account ORDER BY id",
        by_id(id: i64) = file("tests/fixtures/by_id.sql"),
        by_email_and_id(id: i64, email: &str) =
            "SELECT id, email, display_name FROM account WHERE email = $2 AND id = $1",
    ),
    sqlite_queries(
        by_id = "SELECT id, email, display_name FROM account WHERE id = ?1 AND display_name IS NOT NULL",
        by_email_and_id = "SELECT id, email, display_name FROM account WHERE email = ?2 AND id = ?1",
    ),
)]
#[derive(Debug, PartialEq, Eq)]
struct Account;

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
const POSTGRES_FIXTURE: &str = "CREATE TEMP TABLE account AS
    SELECT 7::bigint AS id, 'ada@example.test'::text AS email, NULL::text AS display_name
    UNION ALL SELECT 42, 'grace@example.test', 'Grace'";

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_generated_queries_borrow_rows_and_detach_pooled_results() {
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
        let _ = direct.query(POSTGRES_FIXTURE, &[]).await.unwrap();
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
        };
        assert_eq!(matched.rows().next().unwrap().unwrap(), GRACE);

        let mut pooled = PooledPostgresConnection::connect_tcp(
            address.as_str(),
            credentials,
            BufferPool::new(2, 8192),
        )
        .await
        .unwrap();
        let _ = pooled.query(POSTGRES_FIXTURE, &[]).await.unwrap();
        let first = Account::by_id(&mut pooled, 7).await.unwrap();
        let first_email = first.rows().next().unwrap().unwrap().email;
        let second = Account::by_id(&mut pooled, 42).await.unwrap();
        drop(pooled);

        assert_eq!(first_email, ADA.email);
        assert_eq!(first.rows().next().unwrap().unwrap(), ADA);
        assert_eq!(second.rows().next().unwrap().unwrap(), GRACE);
    });
}

fn runtime() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

#[cfg(feature = "sqlite-test")]
#[test]
fn sqlite_generated_queries_use_overrides_and_decode_borrowed_values() {
    use rowframe::{Connection, RowSource, sqlite::SqliteConnection};
    use rowframe_query::FromRow;

    #[derive(Debug, PartialEq, Eq, FromRow)]
    struct AccountFields<'row> {
        id: i64,
        email: &'row str,
        display_name: Option<&'row str>,
    }

    let mut buffer = Vec::<u8>::with_capacity(8192);
    let start = buffer.as_ptr().addr();
    let storage = start..start + buffer.capacity();
    let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    let _ = db.query(include_str!("fixtures/schema.sql"), &[]).unwrap();
    let _ = db.query(
        "INSERT INTO account VALUES (7, 'ada@example.test', NULL), (42, 'grace@example.test', 'Grace')",
        &[],
    )
    .unwrap();
    runtime().block_on(async {
        let accounts = Account::all(&mut db).await.unwrap();
        let mut rows = accounts.rows();
        let first = rows.next().unwrap().unwrap();
        assert_eq!(first, ADA);
        assert!(storage.contains(&first.email.as_ptr().addr()));
        assert_eq!(rows.next().unwrap().unwrap(), GRACE);
        assert!(rows.next().is_none());

        let found = Account::by_id(&mut db, 42).await.unwrap();
        assert_eq!(found.rows().next().unwrap().unwrap(), GRACE);
        let filtered = Account::by_id(&mut db, 7).await.unwrap();
        assert!(filtered.rows().next().is_none());
        let matched = Account::by_email_and_id(&mut db, 42, "grace@example.test")
            .await
            .unwrap();
        assert_eq!(matched.rows().next().unwrap().unwrap(), GRACE);
    });
    let raw = db
        .query(
            "SELECT id, email, display_name FROM account ORDER BY id",
            &[],
        )
        .unwrap()
        .into_typed::<AccountFields>();
    assert_eq!(
        raw.rows().next().unwrap().unwrap(),
        AccountFields {
            id: 7,
            email: "ada@example.test",
            display_name: None
        }
    );
}
