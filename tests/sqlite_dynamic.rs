#![cfg(feature = "sqlite-async")]

use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::time::Duration;

use rowframe::Error;
use rowframe::sqlite::{
    AsyncSqliteConnection, AsyncSqlitePool, SqliteError, query, query_as, query_scalar, raw_sql,
};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

#[test]
fn dynamic_rows_preserve_parameter_order_and_storage_classes() {
    runtime().block_on(async {
        let mut db = AsyncSqliteConnection::open(":memory:").await.unwrap();
        let label = String::from("local");
        let row = query(
            "SELECT $2 AS wide, $1 AS label, $2 > 0 AS positive, x'' AS bytes, NULL AS absent",
        )
        .bind(&label)
        .bind(65536_i32)
        .fetch_one(&mut db)
        .await
        .unwrap();
        drop(db);

        assert_eq!(row.try_get::<&str, _>("label").unwrap(), "local");
        assert_eq!(row.try_get::<i32, _>(0).unwrap(), 65536);
        assert!(matches!(
            row.try_get::<i16, _>(0),
            Err(Error::DecodeField { .. })
        ));
        assert!(row.try_get::<bool, _>("positive").unwrap());
        assert_eq!(
            row.try_get::<Option<&[u8]>, _>("bytes").unwrap(),
            Some(&[][..])
        );
        assert_eq!(row.try_get::<Option<&str>, _>("absent").unwrap(), None);
        assert!(matches!(
            row.try_get::<&str, _>("bytes"),
            Err(Error::DecodeField { .. })
        ));
        assert!(matches!(
            row.try_get::<i32, _>("missing"),
            Err(Error::Sqlite(SqliteError::ColumnNotFound { .. }))
        ));
        assert!(matches!(
            row.try_get::<i32, _>(99),
            Err(Error::Sqlite(SqliteError::ColumnIndexOutOfBounds { .. }))
        ));
    });
}

#[test]
fn dynamic_first_row_completes_writes_and_streams_release_the_connection() {
    // Prove the opaque return type is Send for any lifetime of a borrowed pool.
    #[allow(clippy::manual_async_fn)]
    fn read_names(
        pool: &AsyncSqlitePool,
    ) -> impl Future<Output = Result<Vec<String>, Error>> + Send {
        async move {
            query_scalar("SELECT name FROM entry ORDER BY id")
                .fetch_all(pool)
                .await
        }
    }

    runtime().block_on(async {
        let pool = AsyncSqlitePool::new(NonZeroUsize::MIN, || {
            AsyncSqliteConnection::open(":memory:")
        })
        .unwrap();
        let result = raw_sql(
            "CREATE TABLE entry(id INTEGER PRIMARY KEY, name TEXT);
             INSERT INTO entry(name) VALUES ('a');
             INSERT INTO entry(name) VALUES ('b');",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(result.rows_affected(), 2);
        assert_eq!(result.last_insert_rowid(), 2);

        let mut connection = pool.acquire().await.unwrap();
        let mut tx = connection.begin().await.unwrap();
        let row =
            query_as::<_, (i64, String)>("UPDATE entry SET name = name || name RETURNING id, name")
                .fetch_one(&mut tx)
                .await
                .unwrap();
        assert_eq!(row, (1, "aa".into()));
        tx.commit().await.unwrap();
        drop(connection);

        let mut rows = query_scalar::<_, i64>(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 100000)
             SELECT n FROM seq",
        )
        .fetch(&pool);
        assert_eq!(
            poll_fn(|cx| rows.as_mut().poll_next(cx))
                .await
                .unwrap()
                .unwrap(),
            1
        );
        drop(rows);
        let names = tokio::time::timeout(Duration::from_secs(2), read_names(&pool))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(names, ["aa", "bb"]);
        assert!(matches!(
            query_scalar::<_, i64>("SELECT id FROM entry WHERE 0")
                .fetch_one(&pool)
                .await,
            Err(Error::NoRows)
        ));
    });
}

#[cfg(all(
    feature = "chrono",
    feature = "uuid",
    feature = "json",
    feature = "serde"
))]
#[test]
fn dynamic_codecs_preserve_existing_sqlite_encodings() {
    use chrono::{DateTime, FixedOffset, NaiveDateTime, Utc};
    use rowframe::sqlite::Json;
    use uuid::Uuid;

    runtime().block_on(async {
        let mut db = AsyncSqliteConnection::open(":memory:").await.unwrap();
        let uuid = Uuid::parse_str("c21cd10b-4d7b-4631-bee1-5dc245b892fa").unwrap();
        let timestamp = DateTime::parse_from_rfc3339("2026-12-06T12:15:30.123+13:00").unwrap();
        let row = query("SELECT $1 AS id, $2 AS timestamp, $3 AS data")
            .bind(uuid)
            .bind(timestamp.with_timezone(&Utc))
            .bind(Json(vec![1_i32, 2]))
            .fetch_one(&mut db)
            .await
            .unwrap();
        assert_eq!(row.get::<Uuid, _>("id"), uuid);
        assert_eq!(row.get::<&[u8], _>("id"), uuid.as_bytes());
        assert_eq!(row.get::<&str, _>("timestamp"), "2026-12-05T23:15:30.123+00:00");
        assert_eq!(row.get::<DateTime<Utc>, _>("timestamp"), timestamp);
        let data = row.get::<Json<Vec<i32>>, _>("data");
        assert_eq!(data.0, [1, 2]);
        assert_eq!(serde_json::to_string(&data).unwrap(), "[1,2]");
        assert_eq!(serde_json::from_str::<Json<Vec<i32>>>("[1,2]").unwrap(), data);

        let legacy = query(
            "SELECT '2026-12-06 12:15:30.123+13:00' AS offset_text,                     '2026-12-06 12:15:30.123' AS naive, 60 AS seconds, 2440587.5 AS julian",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(legacy.get::<DateTime<FixedOffset>, _>("offset_text"), timestamp);
        assert_eq!(legacy.get::<NaiveDateTime, _>("naive"), timestamp.naive_local());
        assert_eq!(legacy.get::<DateTime<Utc>, _>("seconds").timestamp(), 60);
        assert_eq!(legacy.get::<DateTime<Utc>, _>("julian").timestamp(), 0);
    });
}
