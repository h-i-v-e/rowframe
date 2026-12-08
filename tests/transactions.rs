use std::{
    env,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use rowframe::postgres::{
    AsyncPostgresConnection, BufferPool, PooledPostgresConnection, PostgresCredentials,
    PostgresTransactionStatus,
};
use rowframe::{FromRow, Row, RowSource};
use rowframe_query::{Error, ExecuteResult, QueryExecutor, query_row};
use tokio::{net::TcpStream, runtime, time::timeout};

#[query_row(
    schema = "tests/fixtures/transaction_schema.sql",
    queries(
        insert_pair(first: i64, second: i64, label: &str) =
            "INSERT INTO transaction_account VALUES ($1, $3), ($2, $3)",
        delete_through(last: i64) = "DELETE FROM transaction_account WHERE id <= $1",
    ),
    sqlite_queries(
        delete_through = "DELETE FROM transaction_account WHERE id <= ?1",
    ),
)]
struct AccountCommands;

#[query_row(
    schema = "tests/fixtures/transaction_schema.sql",
    queries(
        update_through(last: i64, label: &str) =
            "UPDATE transaction_account SET label = $2 WHERE id <= $1",
        all = "SELECT id, label FROM transaction_account ORDER BY id",
        by_id(id: i64) = "SELECT id, label FROM transaction_account WHERE id = $1",
    ),
    sqlite_queries(
        update_through = "UPDATE transaction_account SET label = ?2 WHERE id <= ?1",
        by_id = "SELECT id, label FROM transaction_account WHERE id = ?1",
    ),
)]
#[derive(Debug, PartialEq, Eq)]
struct Account;

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_generated_commands_commit_and_roll_back_on_direct_connection() {
    test_runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut db = connect(&mut buffer).await;
        create_table(&mut db).await;

        let mut transaction = db.begin().await.unwrap();
        assert_command_counts(&mut transaction).await;
        transaction.commit().await.unwrap();
        assert_eq!(
            db.transaction_status(),
            Some(PostgresTransactionStatus::Idle)
        );
        assert_account(&mut db, "Updated").await;

        let mut transaction = db.begin().await.unwrap();
        let deleted = AccountCommands::delete_through(&mut transaction, 2)
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), 1);
        assert_eq!(Account::all(&mut transaction).await.unwrap().row_count(), 0);
        transaction.rollback().await.unwrap();
        assert_eq!(
            db.transaction_status(),
            Some(PostgresTransactionStatus::Idle)
        );
        assert_account(&mut db, "Updated").await;

        let mut transaction = db.begin().await.unwrap();
        Account::update_through(&mut transaction, 2, "Discarded")
            .await
            .unwrap();
        drop(transaction);
        assert!(db.is_closed());
        assert_eq!(db.transaction_status(), None);
        assert!(matches!(
            db.query("SELECT 1", &[]).await,
            Err(Error::Protocol(_))
        ));
    });
}

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_pooled_transaction_recovers_from_a_failed_command_via_savepoint() {
    const SAVEPOINT: &str = "before \"update\"";

    test_runtime().block_on(async {
        let mut db = connect_pooled().await;
        create_table(&mut db).await;

        let mut transaction = db.begin().await.unwrap();
        AccountCommands::insert_pair(&mut transaction, 1, 2, "Before savepoint")
            .await
            .unwrap();
        transaction.savepoint(SAVEPOINT).await.unwrap();
        let updated = Account::update_through(&mut transaction, 2, "After savepoint")
            .await
            .unwrap();
        assert_eq!(updated.rows_affected(), 2);
        assert!(matches!(
            AccountCommands::insert_pair(&mut transaction, 2, 3, "Duplicate").await,
            Err(Error::Postgres(_))
        ));
        assert_eq!(
            transaction.transaction_status(),
            Some(PostgresTransactionStatus::FailedTransaction)
        );
        transaction.rollback_to(SAVEPOINT).await.unwrap();
        transaction.release_savepoint(SAVEPOINT).await.unwrap();
        let accounts = Account::all(&mut transaction).await.unwrap();
        transaction.commit().await.unwrap();
        assert_eq!(
            db.transaction_status(),
            Some(PostgresTransactionStatus::Idle)
        );
        assert_account(&mut db, "Before savepoint").await;

        let mut transaction = db.begin().await.unwrap();
        assert_eq!(
            AccountCommands::delete_through(&mut transaction, 2)
                .await
                .unwrap()
                .rows_affected(),
            2
        );
        drop(transaction);
        assert!(db.is_closed());
        assert_eq!(db.transaction_status(), None);
        assert!(matches!(
            db.query("SELECT 1", &[]).await,
            Err(Error::Protocol(_))
        ));

        assert_eq!(accounts.row_count(), 2);
        let mut rows = accounts.rows();
        assert_eq!(rows.next().unwrap().unwrap().label, "Before savepoint");
        assert_eq!(rows.next().unwrap().unwrap().label, "Before savepoint");
        assert!(rows.next().is_none());
    });
}

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_cancelling_an_in_flight_transaction_query_discards_the_connection() {
    test_runtime().block_on(async {
        let mut db = connect_pooled().await;
        let mut transaction = db.begin().await.unwrap();
        assert!(
            timeout(
                Duration::from_secs(1),
                transaction.query("SELECT pg_sleep(5)", &[])
            )
            .await
            .is_err()
        );
        assert!(transaction.is_closed());
        drop(transaction);
        assert_eq!(db.transaction_status(), None);
        assert!(matches!(
            db.query("SELECT 1", &[]).await,
            Err(Error::Protocol(_))
        ));
    });
}

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_counts_rows_without_decoding_malformed_values() {
    static DECODES: AtomicUsize = AtomicUsize::new(0);

    struct CountedAccount;

    impl FromRow for CountedAccount {
        type Output<'row> = Account<'row>;

        fn from_row(row: Row<'_>) -> Result<Account<'_>, Error> {
            DECODES.fetch_add(1, Ordering::Relaxed);
            Account::from_row(row)
        }
    }

    test_runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut db = connect(&mut buffer).await;
        // The deployed table accepts a SQL NULL that the generated projection cannot decode.
        let _ = db
            .query(
                "CREATE TEMP TABLE transaction_account (id BIGINT PRIMARY KEY, label TEXT)",
                &[],
            )
            .await
            .unwrap();
        let _ = db
            .query(
                "INSERT INTO transaction_account VALUES (1, 'Ada'), (2, NULL)",
                &[],
            )
            .await
            .unwrap();

        let accounts = Account::all(&mut db).await.unwrap();
        assert_eq!(accounts.row_count(), 2);
        let raw = accounts.into_inner();
        assert_eq!(raw.row_count(), 2);
        let typed = raw.into_typed::<CountedAccount>();
        assert_eq!(typed.row_count(), 2);
        assert_eq!(DECODES.load(Ordering::Relaxed), 0);

        let mut rows = typed.rows();
        assert_eq!(
            rows.next().unwrap().unwrap(),
            Account {
                id: 1,
                label: "Ada"
            }
        );
        assert_eq!(DECODES.load(Ordering::Relaxed), 1);
        assert!(matches!(rows.next(), Some(Err(Error::NullField))));
        assert!(rows.next().is_none());
        assert_eq!(typed.row_count(), 2);
        assert_eq!(DECODES.load(Ordering::Relaxed), 2);
    });
}

#[cfg(feature = "sqlite-test")]
#[test]
fn sqlite_generated_commands_report_affected_rows() {
    test_runtime().block_on(async {
        let mut buffer = Vec::new();
        let mut db = rowframe::sqlite::SqliteConnection::open(":memory:", &mut buffer).unwrap();
        create_table(&mut db).await;
        assert_command_counts(&mut db).await;
        assert_account(&mut db, "Updated").await;
    });
}

#[cfg(feature = "sqlite-async")]
#[test]
fn async_sqlite_generated_queries_hold_owned_rows_across_transactions() {
    use rowframe::sqlite::AsyncSqliteConnection;

    test_runtime().block_on(async {
        let mut db = AsyncSqliteConnection::open(":memory:").await.unwrap();
        db.execute(
            "CREATE TEMP TABLE transaction_account (id BIGINT PRIMARY KEY, label TEXT NOT NULL)",
            &[],
        )
        .await
        .unwrap();

        let mut transaction = db.begin().await.unwrap();
        assert_command_counts(&mut transaction).await;
        let accounts = Account::all(&mut transaction).await.unwrap();
        transaction.commit().await.unwrap();

        let mut transaction = db.begin().await.unwrap();
        let deleted = AccountCommands::delete_through(&mut transaction, 2)
            .await
            .unwrap();
        assert_eq!(deleted.rows_affected(), 1);
        transaction.rollback().await.unwrap();
        assert_account(&mut db, "Updated").await;

        let mut rows = accounts.rows();
        assert_eq!(
            rows.next().unwrap().unwrap(),
            Account {
                id: 2,
                label: "Updated"
            }
        );
        assert!(rows.next().is_none());
    });
}

async fn assert_command_counts(db: &mut impl QueryExecutor) {
    let inserted: ExecuteResult = AccountCommands::insert_pair(db, 1, 2, "Initial")
        .await
        .unwrap();
    assert_eq!(inserted.rows_affected(), 2);
    let updated = Account::update_through(db, 2, "Updated").await.unwrap();
    assert_eq!(updated.rows_affected(), 2);
    let missed = AccountCommands::delete_through(db, 0).await.unwrap();
    assert_eq!(missed.rows_affected(), 0);
    let deleted = AccountCommands::delete_through(db, 1).await.unwrap();
    assert_eq!(deleted.rows_affected(), 1);
}

async fn assert_account(db: &mut impl QueryExecutor, label: &str) {
    let only = Account::by_id(db, 2).await.unwrap().unwrap();
    assert_eq!(only.project().unwrap(), Account { id: 2, label });
}

async fn create_table(db: &mut impl QueryExecutor) {
    let _ = db
        .execute(
            "CREATE TEMP TABLE transaction_account (id BIGINT PRIMARY KEY, label TEXT NOT NULL)",
            #[cfg(feature = "sqlite")]
            None,
            [],
        )
        .await
        .unwrap();
}

async fn connect(buffer: &mut Vec<u8>) -> AsyncPostgresConnection<'_, TcpStream> {
    let (address, password) = postgres_config();
    AsyncPostgresConnection::connect_tcp(address.as_str(), credentials(password.as_deref()), buffer)
        .await
        .unwrap()
}

async fn connect_pooled() -> PooledPostgresConnection<TcpStream> {
    let (address, password) = postgres_config();
    PooledPostgresConnection::connect_tcp(
        address.as_str(),
        credentials(password.as_deref()),
        BufferPool::new(2, 8192),
    )
    .await
    .unwrap()
}

fn postgres_config() -> (String, Option<String>) {
    (
        env::var("ROWFRAME_QUERY_TEST_PG_ADDR").expect("set ROWFRAME_QUERY_TEST_PG_ADDR"),
        env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok(),
    )
}

fn credentials(password: Option<&str>) -> PostgresCredentials<'_> {
    PostgresCredentials {
        user: "rowframe_query",
        database: "rowframe_query",
        password: password.map(str::as_bytes),
    }
}

fn test_runtime() -> runtime::Runtime {
    runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
