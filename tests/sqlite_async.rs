#![cfg(feature = "sqlite-async")]

use std::num::NonZeroUsize;

use rowframe::sqlite::{AsyncSqliteConnection, AsyncSqlitePool};
use rowframe::{Error, RowSource};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
}

#[test]
fn async_results_own_their_rows_and_report_changes() {
    runtime().block_on(async {
        let mut db = AsyncSqliteConnection::open(":memory:").await.unwrap();
        db.batch_execute(
            "CREATE TABLE records (id INTEGER PRIMARY KEY, label TEXT);
             CREATE TABLE audit (id INTEGER);
             CREATE TRIGGER record_insert AFTER INSERT ON records
                 BEGIN INSERT INTO audit VALUES (new.id); END;",
        )
        .await
        .unwrap();
        assert_eq!(
            db.execute(
                "INSERT INTO records VALUES (?1, ?2) RETURNING id",
                &[&17_i64, &"example"],
            )
            .await
            .unwrap(),
            1
        );
        assert_eq!(db.execute("PRAGMA foreign_keys", &[]).await.unwrap(), 0);
        assert_eq!(
            db.query_scalar::<i64>("SELECT count(*) FROM audit", &[])
                .await
                .unwrap(),
            1
        );

        let response = db
            .query(
                "SELECT label AS name FROM records WHERE id = $2 AND label = $1",
                &[&"example", &17_i64],
            )
            .await
            .unwrap();
        let empty = db
            .query("SELECT id, label FROM records WHERE 0", &[])
            .await
            .unwrap();
        drop(db);

        let result: &dyn RowSource = &response;
        let field = result
            .rows()
            .next()
            .unwrap()
            .fields()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(response.columns(), &["name"]);
        assert_eq!(field.as_bytes(), Some(&b"example"[..]));
        assert_eq!(empty.columns(), &["id", "label"]);
        assert_eq!(empty.row_count(), 0);
    });
}

#[test]
fn nested_drop_and_failed_commit_roll_back_before_reuse() {
    runtime().block_on(async {
        let mut db = AsyncSqliteConnection::open(":memory:").await.unwrap();
        db.batch_execute(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE parent (id INTEGER PRIMARY KEY);
             CREATE TABLE child (id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
        )
        .await
        .unwrap();

        let mut outer = db.begin_immediate().await.unwrap();
        outer
            .execute("INSERT INTO parent VALUES (1)", &[])
            .await
            .unwrap();
        let reborrowed: &mut AsyncSqliteConnection = &mut outer;
        let mut inner = reborrowed.begin().await.unwrap();
        inner
            .execute("INSERT INTO parent VALUES (2)", &[])
            .await
            .unwrap();
        drop(inner);
        assert_eq!(
            outer
                .query_scalar::<i64>("SELECT sum(id) FROM parent", &[])
                .await
                .unwrap(),
            1
        );
        let mut inner = outer.begin().await.unwrap();
        inner
            .execute("INSERT INTO parent VALUES (3)", &[])
            .await
            .unwrap();
        inner.commit().await.unwrap();
        outer.commit().await.unwrap();

        let mut tx = db.begin().await.unwrap();
        tx.execute("INSERT INTO child VALUES (99)", &[])
            .await
            .unwrap();
        assert!(matches!(tx.commit().await, Err(Error::Sqlite(_))));
        assert!(db.is_autocommit().await.unwrap());
        assert_eq!(
            db.query_scalar::<i64>("SELECT sum(id) FROM parent", &[])
                .await
                .unwrap(),
            4
        );
        assert_eq!(
            db.query_scalar::<i64>("SELECT count(*) FROM child", &[])
                .await
                .unwrap(),
            0
        );
    });
}

#[test]
fn begin_leaves_raw_transactions_and_rejects_nested_immediate() {
    runtime().block_on(async {
        let mut db = AsyncSqliteConnection::open(":memory:").await.unwrap();
        db.batch_execute("BEGIN").await.unwrap();
        assert!(matches!(db.begin().await, Err(Error::InvalidInput(_))));
        assert!(!db.is_autocommit().await.unwrap());
        db.batch_execute("ROLLBACK").await.unwrap();

        let mut outer = db.begin().await.unwrap();
        assert!(matches!(
            outer.begin_immediate().await,
            Err(Error::InvalidInput(_))
        ));
        assert!(!outer.is_autocommit().await.unwrap());
        outer.commit().await.unwrap();
    });
}

#[test]
fn pool_preserves_memory_database_and_cleans_up_abandoned_writes() {
    runtime().block_on(async {
        let pool = AsyncSqlitePool::new(NonZeroUsize::MIN, || {
            AsyncSqliteConnection::open(":memory:")
        })
        .unwrap();
        let mut first = pool.acquire().await.unwrap();
        first
            .batch_execute(
                "CREATE TABLE records(id INTEGER); BEGIN; INSERT INTO records VALUES (1);",
            )
            .await
            .unwrap();
        drop(first);

        let mut second = pool.acquire().await.unwrap();
        assert!(
            second.is_autocommit().await.unwrap(),
            "pool left the abandoned transaction open"
        );
        assert_eq!(
            second
                .query_scalar::<i64>("SELECT count(*) FROM records", &[])
                .await
                .unwrap(),
            0
        );
        let mut tx = second.begin().await.unwrap();
        tx.execute("INSERT INTO records VALUES (2)", &[])
            .await
            .unwrap();
        drop(tx);
        drop(second);
        let mut third = pool.acquire().await.unwrap();
        assert_eq!(
            third
                .query_scalar::<i64>("SELECT count(*) FROM records", &[])
                .await
                .unwrap(),
            0
        );

        pool.clone().close();
        let error = pool.acquire().await.unwrap_err();
        assert!(
            matches!(error, Error::Io(error) if error.kind() == std::io::ErrorKind::BrokenPipe)
        );
    });
}
