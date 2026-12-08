#![cfg(feature = "sqlite-async")]

use rowframe::sqlite::{AsyncSqliteConnection, SqliteError, query, query_as};
use rowframe_query::{Error, FromNamedRow};
use tokio::runtime::Builder;

#[derive(Debug, PartialEq, FromNamedRow)]
struct Details<Text> {
    #[rowframe(rename = "title")]
    name: Text,
    r#type: Option<Text>,
}

#[derive(Debug, PartialEq, FromNamedRow)]
struct Entry<'__rowframe_row, T> {
    id: T,
    #[rowframe(flatten)]
    details: Details<&'__rowframe_row str>,
    #[rowframe(skip)]
    saved: bool,
}

#[derive(Debug, PartialEq, FromNamedRow)]
struct OwnedEntry {
    id: i64,
    #[rowframe(flatten)]
    details: Details<String>,
}

#[test]
fn named_projection_borrows_and_decodes_out_of_order() {
    Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let mut connection = AsyncSqliteConnection::open(":memory:").await.unwrap();
            let sql = "SELECT NULL AS type, 99 AS ignored, 'Ada' AS title, 7 AS id";
            let row = query(sql).fetch_one(&mut connection).await.unwrap();
            let entry = Entry::<i64>::from_row(&row).unwrap();

            assert_eq!(
                entry,
                Entry {
                    id: 7,
                    details: Details {
                        name: "Ada",
                        r#type: None
                    },
                    saved: false
                }
            );
            assert!(std::ptr::eq(
                entry.details.name,
                row.try_get::<&str, _>("title").unwrap()
            ));
            assert_eq!(
                query_as::<_, OwnedEntry>(sql)
                    .fetch_one(&mut connection)
                    .await
                    .unwrap(),
                OwnedEntry {
                    id: 7,
                    details: Details {
                        name: "Ada".into(),
                        r#type: None,
                    },
                }
            );

            let row = query("SELECT 'Ada' AS title, 7 AS id")
                .fetch_one(&mut connection)
                .await
                .unwrap();
            assert!(matches!(
                Entry::<i64>::from_row(&row),
                Err(Error::Sqlite(SqliteError::ColumnNotFound { name })) if name == "type"
            ));
        });
}

#[cfg(all(feature = "json", feature = "serde"))]
#[test]
fn named_json_projection_distinguishes_json_null_and_sql_null() {
    #[derive(Debug, PartialEq, FromNamedRow)]
    struct JsonEntry<T> {
        #[rowframe(rename = "items", json)]
        values: Vec<T>,
        #[rowframe(json)]
        note: Option<String>,
    }

    Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(async {
            let mut connection = AsyncSqliteConnection::open(":memory:").await.unwrap();
            let sql = "SELECT '[7, 9]' AS items, ?1 AS note";
            let entry = query_as::<_, JsonEntry<i64>>(sql)
                .bind("null")
                .fetch_one(&mut connection)
                .await
                .unwrap();
            assert_eq!(
                entry,
                JsonEntry {
                    values: vec![7, 9],
                    note: None
                }
            );

            let null = query_as::<_, JsonEntry<i64>>(sql)
                .bind(None::<&str>)
                .fetch_one(&mut connection)
                .await;
            assert!(matches!(null, Err(Error::NullField)));

            let invalid = query_as::<_, JsonEntry<i64>>(sql)
                .bind("not JSON")
                .fetch_one(&mut connection)
                .await;
            assert!(matches!(
                invalid,
                Err(Error::DecodeField { target: "Json" })
            ));
        });
}
