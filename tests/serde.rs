#![cfg(feature = "serde")]

use std::{cell::Cell, env, io, ops::Range};

use rowframe::Rows;
use rowframe::postgres::{
    AsyncPostgresConnection, BufferPool, PooledPostgresConnection, PostgresCredentials,
};
use rowframe_query::{Error, FromRow, QueryExecutor, RowSource, TypedResponse, query_row};
use serde::Serialize;
use serde_json::{Serializer, Value, json, ser::Formatter};
use tokio::runtime::{Builder, Runtime};

#[query_row(
    schema = "tests/fixtures/serde_schema.sql",
    queries(
        through_id(max_id: i64) = "SELECT id AS \"ItemID\", label, note AS \"type\", payload
            FROM serde_item WHERE id <= $1 ORDER BY id",
        by_id(id: i64) = "SELECT id AS \"ItemID\", label, note AS \"type\", payload
            FROM serde_item WHERE id = $1",
    ),
    sqlite_queries(
        through_id = "SELECT id AS \"ItemID\", label, note AS \"type\", payload
            FROM serde_item WHERE id <= ?1 ORDER BY id",
        by_id = "SELECT id AS \"ItemID\", label, note AS \"type\", payload
            FROM serde_item WHERE id = ?1",
    ),
)]
#[allow(non_snake_case)]
struct BorrowedItem;

#[query_row(
    schema = "tests/fixtures/serde_schema.sql",
    owned,
    queries(
        by_id(id: i64) = "SELECT id AS \"ItemID\", label, note AS \"type\", payload
            FROM serde_item WHERE id = $1",
    ),
    sqlite_queries(
        by_id = "SELECT id AS \"ItemID\", label, note AS \"type\", payload
            FROM serde_item WHERE id = ?1",
    ),
)]
#[allow(non_snake_case)]
struct OwnedItem;

struct HiddenText<'row>(&'row str);

impl<'row> rowframe::FromSql<'row> for HiddenText<'row> {
    fn from_sql(field: rowframe::Field<'row>) -> Result<Self, Error> {
        rowframe::FromSql::from_sql(field).map(Self)
    }
}

#[query_row(
    schema = "tests/fixtures/serde_schema.sql",
    omit_null = only(display_name, selected_payload),
    rename = all(camelCase, _type => "type", label => "caption", private => "caption"),
    columns(private => HiddenText<'row>),
    skip(private),
    queries(
        through_id(max_id: i64) = "SELECT id AS item_id, label, note AS display_name,
            note AS _type, payload, payload AS selected_payload, label AS private
            FROM serde_item WHERE id <= $1 ORDER BY id",
        by_id(id: i64) = "SELECT id AS item_id, label, note AS display_name,
            note AS _type, payload, payload AS selected_payload, label AS private FROM serde_item WHERE id = $1",
    ),
    sqlite_queries(
        through_id = "SELECT id AS item_id, label, note AS display_name,
            note AS _type, payload, payload AS selected_payload, label AS private
            FROM serde_item WHERE id <= ?1 ORDER BY id",
        by_id = "SELECT id AS item_id, label, note AS display_name,
            note AS _type, payload, payload AS selected_payload, label AS private FROM serde_item WHERE id = ?1",
    ),
)]
struct SelectiveItem;

#[query_row(
    schema = "tests/fixtures/serde_schema.sql",
    owned,
    omit_null = all,
    rename = only(_type => "type"),
    queries(
        by_id(id: i64) = "SELECT id AS \"ItemID\", label AS item_label, note AS _type, payload
            FROM serde_item WHERE id = $1",
    ),
    sqlite_queries(
        by_id = "SELECT id AS \"ItemID\", label AS item_label, note AS _type, payload
            FROM serde_item WHERE id = ?1",
    ),
)]
#[allow(non_snake_case)]
struct OwnedCompactItem;

#[query_row(
    schema = "tests/fixtures/serde_schema.sql",
    omit_null = all,
    rename = all(camelCase),
    queries(
        first = "SELECT note AS display_name FROM serde_item ORDER BY id LIMIT 1",
        last = "SELECT note AS display_name FROM serde_item ORDER BY id DESC LIMIT 1",
    ),
)]
struct DisplayName;

#[query_row(
    schema = "tests/fixtures/serde_schema.sql",
    required(display_name),
    queries(by_id(id: i64) = "SELECT note AS display_name FROM serde_item WHERE id = $1"),
    sqlite_queries(by_id = "SELECT note AS display_name FROM serde_item WHERE id = ?1"),
)]
struct RequiredDisplayName;

#[test]
#[ignore = "requires PostgreSQL at ROWFRAME_QUERY_TEST_PG_ADDR with rowframe_query user/database"]
fn postgres_serializes_borrowed_generated_rows_and_detached_pooled_results() {
    let address = env::var("ROWFRAME_QUERY_TEST_PG_ADDR").expect("set ROWFRAME_QUERY_TEST_PG_ADDR");
    let password = env::var("ROWFRAME_QUERY_TEST_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: "rowframe_query",
        database: "rowframe_query",
        password: password.as_deref().map(str::as_bytes),
    };
    runtime().block_on(async {
        let (mut buffer, storage) = receive_buffer();
        let mut direct =
            AsyncPostgresConnection::connect_tcp(address.as_str(), credentials, &mut buffer)
                .await
                .unwrap();
        populate(&mut direct).await;
        check_serialization(&mut direct, storage).await;

        let mut pooled = PooledPostgresConnection::connect_tcp(
            address.as_str(),
            credentials,
            BufferPool::new(2, 8192),
        )
        .await
        .unwrap();
        populate(&mut pooled).await;
        let many = BorrowedItem::through_id(&mut pooled, 2).await.unwrap();
        let single = BorrowedItem::by_id(&mut pooled, 1).await.unwrap();
        drop(pooled);

        assert_eq!(serde_json::to_value(many).unwrap(), json!([ada(), grace()]));
        assert_eq!(serde_json::to_value(single).unwrap(), ada());
    });
}

#[cfg(feature = "sqlite-test")]
#[test]
fn sqlite_serializes_borrowed_generated_rows() {
    use rowframe::sqlite::SqliteConnection;

    let (mut buffer, storage) = receive_buffer();
    let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
    runtime().block_on(async {
        populate(&mut db).await;
        check_serialization(&mut db, storage).await;
    });
}

async fn populate(db: &mut impl QueryExecutor) {
    // A deployed table can drift from the checked schema. The nullable label lets
    // the test insert a row that passes cardinality checks and fails to decode.
    let _ = db
        .execute(
            "CREATE TEMP TABLE serde_item (id BIGINT PRIMARY KEY, label TEXT, note TEXT, payload BYTEA)",
            #[cfg(feature = "sqlite")]
            None,
            [],
        )
        .await
        .unwrap();
    let _ = db
        .execute(
            "INSERT INTO serde_item VALUES (1, 'Ada', NULL, $1), (2, 'Grace', 'Rear deck', NULL)",
            #[cfg(feature = "sqlite")]
            Some("INSERT INTO serde_item VALUES (1, 'Ada', NULL, ?1), (2, 'Grace', 'Rear deck', NULL)"),
            [&[0_u8, 255]],
        )
        .await
        .unwrap();
}

async fn check_serialization(db: &mut impl QueryExecutor, storage: Range<usize>) {
    let empty = BorrowedItem::through_id(db, 0).await.unwrap();
    assert_eq!(serde_json::to_value(empty).unwrap(), json!([]));
    let one = BorrowedItem::through_id(db, 1).await.unwrap();
    assert_eq!(serde_json::to_value(one).unwrap(), json!([ada()]));

    assert_borrowed_response(
        BorrowedItem::through_id(db, 2).await.unwrap(),
        &storage,
        json!([ada(), grace()]),
        FieldWrites { text: 3, bytes: 1 },
    );

    let missing = BorrowedItem::by_id(db, 0).await.unwrap();
    assert_eq!(serde_json::to_value(missing).unwrap(), Value::Null);
    let borrowed = BorrowedItem::by_id(db, 2).await.unwrap();
    assert_eq!(serde_json::to_value(borrowed).unwrap(), grace());

    let owned: Option<OwnedItem> = OwnedItem::by_id(db, 1).await.unwrap();
    let owned_missing = OwnedItem::by_id(db, 0).await.unwrap();
    assert_eq!(serde_json::to_value(owned).unwrap(), ada());
    assert_eq!(serde_json::to_value(owned_missing).unwrap(), Value::Null);

    check_configured_serialization(db, &storage).await;

    let _ = db
        .execute(
            "INSERT INTO serde_item (id) VALUES (3)",
            #[cfg(feature = "sqlite")]
            None,
            [],
        )
        .await
        .unwrap();
    assert_null_decode_error(BorrowedItem::through_id(db, 3).await.unwrap());
    assert_null_decode_error(BorrowedItem::by_id(db, 3).await.unwrap());
}

async fn check_configured_serialization(db: &mut impl QueryExecutor, storage: &Range<usize>) {
    let ada = json!({
        "itemId": 1, "caption": "Ada", "type": null, "payload": [0, 255],
        "selectedPayload": [0, 255],
    });
    let grace = json!({
        "itemId": 2, "caption": "Grace", "displayName": "Rear deck", "type": "Rear deck",
        "payload": null,
    });
    let empty = SelectiveItem::through_id(db, 0).await.unwrap();
    assert_eq!(serde_json::to_value(empty).unwrap(), json!([]));
    assert_borrowed_response(
        SelectiveItem::through_id(db, 2).await.unwrap(),
        storage,
        json!([ada, grace]),
        FieldWrites { text: 4, bytes: 2 },
    );

    let found = SelectiveItem::by_id(db, 1).await.unwrap();
    assert_eq!(found.as_ref().unwrap().project().unwrap().private.0, "Ada");
    assert_eq!(serde_json::to_value(found).unwrap(), ada);
    let missing = SelectiveItem::by_id(db, 0).await.unwrap();
    assert_eq!(serde_json::to_value(missing).unwrap(), Value::Null);

    let owned: Option<OwnedCompactItem> = OwnedCompactItem::by_id(db, 1).await.unwrap();
    assert_eq!(
        serde_json::to_value(owned).unwrap(),
        json!({"ItemID": 1, "item_label": "Ada", "payload": [0, 255]})
    );
    let owned = OwnedCompactItem::by_id(db, 2).await.unwrap();
    assert_eq!(
        serde_json::to_value(owned).unwrap(),
        json!({"ItemID": 2, "item_label": "Grace", "type": "Rear deck"})
    );
    let missing = OwnedCompactItem::by_id(db, 0).await.unwrap();
    assert_eq!(serde_json::to_value(missing).unwrap(), Value::Null);

    {
        let first = DisplayName::first(db).await.unwrap().unwrap();
        assert_eq!(serde_json::to_string(&first).unwrap(), "{}");
    }
    {
        let last = DisplayName::last(db).await.unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(last).unwrap(),
            json!({"displayName": "Rear deck"})
        );
    }

    assert_null_decode_error(RequiredDisplayName::by_id(db, 1).await.unwrap());
    let last = RequiredDisplayName::by_id(db, 2).await.unwrap().unwrap();
    assert_eq!(last.project().unwrap().display_name, "Rear deck");
    assert_eq!(
        serde_json::to_value(last).unwrap(),
        json!({"display_name": "Rear deck"})
    );
}

fn assert_borrowed_response<R: RowSource, T: FromRow>(
    response: TypedResponse<R, T>,
    storage: &Range<usize>,
    expected: Value,
    expected_writes: FieldWrites,
) where
    for<'row> T::Output<'row>: Serialize,
{
    let counted = TypedResponse::<_, T>::new(CountedResponse {
        inner: response.into_inner(),
        row_reads: Cell::new(0),
    });
    let mut output = Vec::new();
    let mut writes = FieldWrites::default();
    let formatter = BorrowedFieldFormatter {
        storage,
        writes: &mut writes,
    };
    counted
        .serialize(&mut Serializer::with_formatter(&mut output, formatter))
        .unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), expected);
    assert_eq!(writes, expected_writes);
    assert_eq!(counted.into_inner().row_reads.get(), 1);
}

fn assert_null_decode_error(value: impl Serialize) {
    let error = serde_json::to_string(&value).unwrap_err();
    assert_eq!(error.to_string(), Error::NullField.to_string());
}

fn runtime() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

fn receive_buffer() -> (Vec<u8>, Range<usize>) {
    let buffer = Vec::<u8>::with_capacity(8192);
    let start = buffer.as_ptr().addr();
    let storage = start..start + buffer.capacity();
    (buffer, storage)
}

fn ada() -> Value {
    json!({"ItemID": 1, "label": "Ada", "type": null, "payload": [0, 255]})
}

fn grace() -> Value {
    json!({"ItemID": 2, "label": "Grace", "type": "Rear deck", "payload": null})
}

struct CountedResponse<R> {
    inner: R,
    row_reads: Cell<usize>,
}

impl<R: RowSource> RowSource for CountedResponse<R> {
    fn rows(&self) -> Rows<'_> {
        self.row_reads.set(self.row_reads.get() + 1);
        self.inner.rows()
    }

    fn row_count(&self) -> usize {
        panic!("serialization should stream rows without counting them first");
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FieldWrites {
    text: usize,
    bytes: usize,
}

struct BorrowedFieldFormatter<'a> {
    storage: &'a Range<usize>,
    writes: &'a mut FieldWrites,
}

impl Formatter for BorrowedFieldFormatter<'_> {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        if matches!(fragment, "Ada" | "Grace" | "Rear deck") {
            assert!(self.storage.contains(&fragment.as_ptr().addr()));
            self.writes.text += 1;
        }
        writer.write_all(fragment.as_bytes())
    }

    fn write_byte_array<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        value: &[u8],
    ) -> io::Result<()> {
        assert!(self.storage.contains(&value.as_ptr().addr()));
        self.writes.bytes += 1;
        serde_json::ser::CompactFormatter.write_byte_array(writer, value)
    }
}
