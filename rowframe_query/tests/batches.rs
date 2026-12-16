use std::{env, num::NonZeroU32};

use rowframe::postgres::{
    AsyncPostgresConnection, BufferPool, PooledPostgresConnection, PostgresCredentials,
};
use rowframe_query::{Error, QueryExecutor, query_row};

struct Filter {
    first_id: i64,
}

#[query_row(
    schema = "tests/fixtures/schema.sql",
    queries(
        scan(filter: &Filter) -> batches =
            "SELECT id, email FROM account WHERE id >= :first_id ORDER BY id",
    )
)]
struct Account;

#[cfg(feature = "postgres-array")]
#[query_row(
    schema = "tests/fixtures/schema.sql",
    queries(
        by_ids(ids: &[i64]) =
            "SELECT id, email FROM account WHERE id = ANY($1) ORDER BY id",
        by_emails(emails: &[&str]) =
            "SELECT id, email FROM account WHERE email = ANY($1) ORDER BY id",
    )
)]
struct AccountGroup;

#[query_row(
    scalar,
    schema = "tests/fixtures/schema.sql",
    queries(
        emails(first_id: i64) -> batches = "SELECT email FROM account WHERE id >= $1 ORDER BY id",
        id(id: i64) -> one = "SELECT id FROM account WHERE id = $1",
    )
)]
struct Scalars;

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_typed_batches_borrow_current_rows_and_release_the_connection() {
    let address = env::var("ROWFRAME_QUERY_TEST_PG_ADDR").unwrap();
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
            let mut buffer = Vec::new();
            let mut direct =
                AsyncPostgresConnection::connect_tcp(&address, credentials, &mut buffer).await?;
            exercise(&mut direct).await?;

            let mut pooled = PooledPostgresConnection::connect_tcp(
                &address,
                credentials,
                BufferPool::new(2, 8192),
            )
            .await?;
            exercise(&mut pooled).await?;
            let mut transaction = pooled.begin().await?;
            check_early_close(&mut transaction).await?;
            transaction.commit().await?;
            Ok::<_, Error>(())
        })
        .unwrap();
}

async fn exercise(db: &mut impl QueryExecutor) -> Result<(), Error> {
    db.execute_command(
        "CREATE TEMP TABLE account (id BIGINT PRIMARY KEY, email TEXT NOT NULL)",
        [],
    )
    .await?;
    db.execute_command(
        "INSERT INTO account SELECT i, i::text FROM generate_series(1, 6) AS i",
        [],
    )
    .await?;

    #[cfg(feature = "postgres-array")]
    {
        let rows = AccountGroup::by_ids(db, &[5, 2, 5, 77]).await?;
        let ids = rows
            .rows()
            .map(|row| row.map(|r| r.id))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ids, [2, 5]);
        drop(rows);
        assert_eq!(AccountGroup::by_ids(db, &[]).await?.rows().count(), 0);
        let emails = AccountGroup::by_emails(db, &["6", "missing"]).await?;
        assert_eq!(emails.rows().next().unwrap()?.email, "6");
    }

    let size = NonZeroU32::new(2).unwrap();
    {
        let mut reader = {
            let filter = Filter { first_id: 2 };
            Account::scan(db, &filter, size).await?
        };
        for expected in [&[2, 3][..], &[4, 5], &[6]] {
            let batch = reader.next_batch().await?.unwrap();
            let mut rows = batch.rows();
            for &id in expected {
                let row = rows.next().unwrap()?;
                assert_eq!(row.id, id);
                assert_eq!(row.email, id.to_string());
            }
            assert!(rows.next().is_none());
        }
        assert!(reader.next_batch().await?.is_none());
    }
    {
        let mut empty = Scalars::emails(db, 7, size).await?;
        assert!(empty.next_batch().await?.is_none());
    }
    check_early_close(db).await
}

async fn check_early_close(db: &mut impl QueryExecutor) -> Result<(), Error> {
    let mut reader = Scalars::emails(db, 1, NonZeroU32::MIN).await?;
    let batch = reader.next_batch().await?.unwrap();
    let email: &str = batch.rows().next().unwrap()?;
    assert_eq!(email, "1");
    reader.close().await?;
    assert_eq!(Scalars::id(db, 6).await?, 6);
    Ok(())
}
