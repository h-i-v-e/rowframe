# Rowframe driver guide

A Rust client for PostgreSQL with borrowed rows and reusable result storage. Direct connections take a `&mut Vec<u8>`. Query results borrow that vector, and its capacity is reused on the next execution.

Rowframe reads PostgreSQL response frames directly into the vector. Each column can use the server’s binary or text format.

Over Unix sockets and plain TCP, queries and row iteration allocate nothing once the receive buffer has sufficient capacity when using up to 16 PostgreSQL parameters with built-in encodings. Larger PostgreSQL parameter lists allocate temporary descriptors. Custom encoders can reuse a connection-owned scratch buffer. TLS uses rustls transport buffers.

## Prepare a statement over a Unix socket

This example uses a local PostgreSQL role with peer or trust authentication.
For a TCP connection on any supported platform, see the
[borrowed rows example](https://github.com/h-i-v-e/rowframe/blob/main/rowframe/examples/borrowed_rows.rs).

```rust
use rowframe::postgres::PostgresConnection;
use rowframe::{Connection, Statement};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut buffer = Vec::with_capacity(64 * 1024);
    let mut db = PostgresConnection::connect_unix(
        "/tmp/.s.PGSQL.5432",
        "app",
        "app",
        &mut buffer,
    )?;
    let mut statement = db.prepare("SELECT $1::bigint")?;
    let response = statement.query(&[&42_i64])?;
    for row in response.rows() {
        for field in row.fields() {
            let value: i64 = field?.try_into()?;
            assert_eq!(value, 42);
        }
    }
    Ok(())
}
```

For a one-off query, use `db.query(sql, params)`. Pass the full socket filename to `PostgresConnection::connect_unix`. Queries return a `Response` that borrows the buffer. A prepared statement implements `Statement` and borrows the connection.

Pass borrowed values as a `&[&dyn postgres::ToSql]`. Implementations cover signed integers, floats, booleans, strings, bytes, and `Option<T>`. Implement `postgres::ToSql` for domain types to supply the PostgreSQL type, wire format, and payload.

## Async queries

Async PostgreSQL connections and transactions accept SQL and an argument slice
for typed reads and updates.

```rust
let users = db.query_typed::<User<'_>>(
    "SELECT id, name FROM users WHERE id > $1 ORDER BY id",
    &[&after_id],
).await?;
for user in users.rows() {
    println!("{}", user?.name);
}

let changed = db.execute_count(
    "UPDATE users SET name = $2 WHERE id = $1",
    &[&user_id, &name],
).await?;
```

Use `query_one` or `query_optional` for checked single-row results and call
`.project()` to borrow the fields. Use `query_value`, `query_optional_value` or
`query_values` for owned first-column values. These methods use the prepared
statement cache and positional codecs.

## Reading fields

The target type of `decode_next()` or `try_into()` determines how a field is interpreted. Scalar conversions return values. `&str` and `&[u8]` borrow the result buffer. Use `Option<T>` to keep SQL `NULL`, or `field.as_bytes()` to inspect the original wire bytes as an `Option<&[u8]>`.

```rust
let response = db.query("SELECT id, label FROM items", &[])?;
for row in response.rows() {
    row.require_field_count(2)?;
    let mut fields = row.fields();
    let id: i64 = fields.decode_next()?;
    let label: Option<&str> = fields.decode_next()?;
}
```

PostgreSQL's regular queries request binary results and skip portal descriptions. Choose the Rust target type based on the SQL expression. Conversions can fail on an invalid byte width, numeric overflow or invalid text. Types with the same byte width can be interpreted as each other.

Binary PostgreSQL `SMALLINT`, `INTEGER`, and `BIGINT` can all be read into an `i64`. A UUID converts to `u128` in binary or text format. Byte slices borrow the wire bytes, so binary format exposes a `BYTEA` payload directly.

Implement `FromSql<'row>` for custom Rust field types. Its optional
`from_sql_typed` method also receives the SQL type name when a caller knows
it. An implementation can return a value borrowing from the field. Built-in
field conversions and generated row decoders use this same trait.

The PostgreSQL `ToSql::encode_for` method receives the parameter's declared
OID when known. It lets a codec select the right wire format for types that
share a Rust representation, such as `json` and `jsonb`. Enable `uuid`,
`chrono`, `decimal`, `json`, `postgres-array`, `postgres-interval`, or `postgres-postgis` to add
the corresponding codecs. The `codec` module exposes the optional Rust types.

`postgres::PgArray` retains array dimensions, lower bounds, and nullable
elements. For a user-defined array, supply the array and element OIDs from
the current database to `ParameterBuffer::encode_array`. Decode with
`FromSql::from_sql_typed` and the qualified SQL type, such as `public.role_type[]`.

`postgres::PgInterval` preserves signed months, days, and microseconds from
binary `INTERVAL` values. With `chrono`, checked conversion to a fixed duration
treats each day as 24 hours and rejects calendar months. Conversion from a
Chrono duration requires exact microsecond precision.

### PostGIS

Enable `postgres-postgis` to use the types in `rowframe::postgres::postgis`.
`GeometryRef` and `GeographyRef` borrow binary or hexadecimal EWKB from the
row. The corresponding owned types let you retain a value after releasing
the response. The codecs retain the coordinate dimensions, SRID, empty
shapes, and nested geometry. Bounding boxes and geometry dumps have their own
types. Enable `postgres-postgis-raster` or `postgres-postgis-topology` for
types from those PostgreSQL extensions.

Bind spatial parameters using a cast, a typed column assignment, or an OID
resolved on the active connection. Some extension types, including
`box2d`, `box3d`, and native `raster`, require text result fields. Use
`query_raw` or `query_cached_with_formats` to select the format for each
result column.

With `serde`, borrowed spatial values serialize from the row without
building an owned geometry. Spatial JSON carries the shape, coordinates,
dimensions, and SRID. The GeoJSON adapter is available for compatible values.

## Typed rows

Implement `FromRow` to map fields in SQL result order. The associated `Output<'row>` can contain references into the response buffer. For a fully owned row type, use `type Output<'row> = Self`.

```rust
use rowframe::{Connection, Error, FromRow, Row, RowSource};

struct User<'row> {
    id: i64,
    name: &'row str,
}

impl FromRow for User<'_> {
    type Output<'row> = User<'row>;

    fn from_row<'row>(row: Row<'row>) -> Result<User<'row>, Error> {
        row.require_field_count(2)?;
        let mut fields = row.fields();
        let id = fields.decode_next()?;
        let name = fields.decode_next()?;
        fields.next().transpose()?;
        Ok(User { id, name })
    }
}

let users = db.query("SELECT id, name FROM users", &[])?.into_typed::<User<'_>>();
for user in &users {
    let user = user?;
    println!("{} {}", user.id, user.name);
}
```

`TypedResponse` keeps the original response and decodes each row as you iterate. Use `users.rows()` to start another pass. With a pooled PostgreSQL connection, call `take_buffer()?` before `into_typed::<User<'_>>()` to keep the typed response after returning the connection to the pool.

## PostgreSQL formats and parameters

Use `PostgresFormat::Text` for unknown result types, including types with text-only output. Use `PostgresFormat::Binary` for native binary values. If a query needs both, pass `PostgresFormats::PerColumn(&formats)` to `query_raw` or `prepare_raw`. Conversions interpret the bytes using the selected format and target Rust type.

For one-off queries, PostgreSQL receives the parameter types from the supplied values. With `prepare(sql)` or `prepare_raw(sql, formats)`, PostgreSQL infers the types from the SQL. Use column context or explicit casts such as `$1::bigint` to guide inference. Rowframe sends the input formats and encoded values when executing the prepared statement. The encodings must match the inferred types. Preparation skips `Describe`, so type inference adds no metadata exchange or extra round trip.

```rust
use rowframe::{Connection, Statement};

let id = 42_i64;
let label = Some("O'Brien");
let mut statement = db.prepare("SELECT $1::bigint, $2::text")?;
let response = statement.query(&[&id, &label])?;
```

Use `prepare_typed(sql, types)` or PostgreSQL's `prepare_typed_raw(sql, types, formats)` to declare parameter types up front. PostgreSQL uses `postgres::ParamType` values, including `ParamType::Infer` for individual parameters.

PostgreSQL encoders can borrow existing bytes with `EncodedParameter::binary` or `EncodedParameter::text`. To generate a payload, append bytes to the supplied `ParameterBuffer` and return `EncodedParameter::written`. `postgres::Param` wraps payloads that are already encoded. Use `postgres::types` for catalog OIDs and `types::from_oid(oid)` for user-defined types. Override `postgres::ToSql::sql_type()` to retain the OID when binding `None::<T>`.

## PostgreSQL over TCP and TLS

Enable the features for the transport you use.

| Cargo feature | Entry points |
| --- | --- |
| `postgres-tcp` | `PostgresConnection::connect_tcp` |
| `postgres-async` | `AsyncPostgresConnection::connect_tcp` and `connect_unix` on Unix |
| `postgres-tls` | `PostgresConnection::connect_tls` with rustls |
| `postgres-async-tls` | `AsyncPostgresConnection::connect_tls` with Tokio and rustls |

Async queries borrow their connection exclusively. Dropping a future after
its exchange starts closes the connection. To execute SQL in parallel on the
server, use independent connections.

For a local server, `connect_unix` takes the full socket filename, for example
`/var/run/postgresql/.s.PGSQL.5432`. The URL configuration accepts a directory
instead, as in `postgres:///app?host=%2Fvar%2Frun%2Fpostgresql&port=5432&user=reader`.
Choose the path explicitly. A TCP host and a Unix socket can identify different
clusters and use different authentication rules.

### Pipeline independent statements

With `postgres-async`, use a reusable `PostgresPipeline` for independent work
on a direct or pooled connection. Each queue entry has a separate result.
PostgreSQL still executes the statements in order. Overlapping requests removes
the need to wait for each response before sending the next statement.

```rust
use rowframe::postgres::PostgresPipeline;

let mut queue = PostgresPipeline::new();
queue.query("SELECT email FROM account WHERE id = $1", &[&7_i64])?;
queue.query("SELECT name FROM team WHERE id = $1", &[&3_i64])?;
for outcome in db.pipeline(&mut queue).await? {
    for row in outcome?.rows() {
        let value: &str = row.fields().decode_next()?;
        println!("{value}");
    }
}
```

The queue encodes inputs as you append them. Reserve one bounded group at a
time. All replies borrow the same receive buffer and the queue reuses its
request and result storage. To run the same SQL repeatedly, prepare it once
and supply an empty queue and an iterator of parameter sets.

```rust
let mut stmt = db.prepare("SELECT email FROM account WHERE id = $1").await?;
let ids = [7_i64, 9, 12];
let replies = stmt.pipeline(&mut queue, ids.iter().map(|id| [id])).await?;
for (id, reply) in ids.iter().zip(replies) {
    println!("{id} matched {} rows", reply?.rows_affected());
}
```

Each entry ends with its own PostgreSQL Sync. In autocommit, later statements
can succeed after an earlier error. Inside a transaction, the normal failed
transaction rules apply. The outer result covers submission and transport
errors. Check every iterator item to observe individual SQL errors. Dropping
the iterator skips inspection of already completed work. A connection lost
during a write can leave the outcome uncertain, so avoid blind retries.

If the inputs form one set and order and multiplicity are unimportant, use
`WHERE id = ANY($1)` with `PgArrayRef(&ids)` and the `postgres-array` feature.
That sends one SQL statement and uses one statement snapshot. Use the portal
API below to bound the amount of a large result held in memory.

### Read PostgreSQL rows in batches

Direct and pooled async connections expose `query_batches`. It requests up
to the given number of rows at a time and reuses the connection's receive
buffer. Rows borrow the current batch.

```rust
use std::num::NonZeroU32;

let mut batches = db
    .query_batches(
        "SELECT id, label FROM event ORDER BY id",
        &[],
        NonZeroU32::new(256).unwrap(),
    )
    .await?;
while let Some(batch) = batches.next_batch().await? {
    for row in batch.rows() {
        write_row(row)?;
    }
}
```

The reader holds the connection until the query finishes. Call
`batches.close().await?` to stop between batches and reuse the connection.
Dropping an unfinished reader or cancelling an in-flight fetch closes the
socket. A batch limits the row count and can still grow to fit a large row.

### Aurora PostgreSQL

Use the AWS-provided cluster or instance endpoint as the host and certificate name. Pass the AWS [RDS CA bundle](https://docs.aws.amazon.com/AmazonRDS/latest/AuroraUserGuide/UsingWithRDS.SSL.html) to `PostgresTlsConfig::from_pem`. This config validates the server's certificate chain and hostname, equivalent to `verify-full` with the supplied roots. The TLS constructors require a successful TLS handshake.

```rust
use rowframe::postgres::{AsyncPostgresConnection, PostgresCredentials, PostgresFormat, PostgresTlsConfig};

// Supply the cluster endpoint, database role, and a password or IAM token.
let tls = PostgresTlsConfig::from_pem(&ca_bundle_pem)?;
let credentials = PostgresCredentials {
    user,
    database,
    password: Some(password_or_token.as_bytes()),
};
let mut buffer = Vec::with_capacity(64 * 1024);
let mut db = AsyncPostgresConnection::connect_tls(
    (host, 5432), host, credentials, &tls, &mut buffer,
).await?;
let response = db.query_raw("SELECT 1::bigint", &[], PostgresFormat::Binary).await?;
for row in response.rows() {
    let value: i64 = row.fields().next().expect("result column")?.try_into()?;
    assert_eq!(value, 1);
}
```

Password authentication supports SCRAM-SHA-256, SCRAM-SHA-256-PLUS with TLS channel binding, and legacy MD5. For [AWS IAM database authentication](https://docs.aws.amazon.com/AmazonRDS/latest/AuroraUserGuide/UsingWithRDS.IAMDBAuth.Connecting.AWSCLI.PostgreSQL.html), generate the token in your application or with the AWS CLI and pass its bytes as the password. Generate it for the AWS endpoint and database role you connect as. The cleartext password exchange required by IAM runs inside verified TLS.

## Async PostgreSQL notifications

With `postgres-async`, `PostgresListener` owns a dedicated connection for subscriptions. It supports TCP and Unix sockets. Enable `postgres-async-tls` for `PostgresListener::connect_tls` with certificate verification.

```rust
use rowframe::postgres::PostgresListener;

let mut listener = PostgresListener::connect_tcp(addr, credentials).await?;
listener.listen("parking_worker").await?;
rescan_pending_work().await?;
loop {
    let notification = listener.recv().await?;
    wake_worker(notification.channel(), notification.payload());
}
```

After a disconnect, create a new listener, resubscribe, and then rescan durable work through a query connection. Subscriptions take effect before `listen` returns. Cancelling a `recv` wait keeps unread frames for the next call. A listener can subscribe to several channels, and `unlisten` and `unlisten_all` remove subscriptions. Notification delivery follows PostgreSQL transaction commit. [PostgreSQL `LISTEN`](https://www.postgresql.org/docs/17/sql-listen.html) · [PostgreSQL `NOTIFY`](https://www.postgresql.org/docs/17/sql-notify.html)

## PostgreSQL connection settings

Enable `postgres-config` to parse a single-endpoint `postgres://` or
`postgresql://` URL into `PostgresConnectionOptions`. Apply application
defaults with `from_url` and load any external credentials and trust roots
before constructing a `PostgresConnectionConfig`. Choose
`PostgresTransport::Plaintext` for TCP or Unix sockets, or enable
`postgres-async-tls` and supply `PostgresTransport::Tls` for TLS over TCP.
`hostaddr` selects the TCP address while the host supplies the TLS identity.

The same config opens pooled query connections with `connect` and dedicated
listeners with `connect_listener`. Use `connect_subscribed_listener` to
activate subscriptions before rescanning durable work after a reconnect.

## Scalar queries

`query_scalar` requires exactly one row and one column. Its result can outlive
the response buffer. For text and bytes, use an owned `String` or `Vec<u8>`.
The same methods work on prepared statements.

```rust
let database: String = db.query_scalar("SELECT current_database()::text", &[]).await?;
let count: i64 = db.query_scalar("SELECT count(*) FROM event", &[]).await?;
let amount: Option<i64> = db
    .query_scalar_optional("SELECT amount FROM event WHERE id = $1", &[&event_id])
    .await?;
```

Use `query_scalar_optional` when the query may return no row. To distinguish
a missing row from SQL NULL, use an optional scalar type. For example,
`query_scalar_optional::<Option<i64>>` gives `None` for a missing row and
`Some(None)` for a NULL value. Both methods report extra rows or columns as
errors. Blocking connections call the methods without `.await`.

## Command results and transactions

Use `execute` on a PostgreSQL connection or prepared statement to obtain
`ExecuteResult::rows_affected()` from the server's command completion.
PostgreSQL server errors expose `sqlstate()` and `constraint()`, when supplied.

To count rows already in a raw, pooled, or typed response, use
`row_count()`. It runs only when called and walks the row frames without
decoding their fields. Normal row iteration and Serde serialization need no
counting pass.

Blocking and async PostgreSQL connections provide `begin()` with the session
defaults and `begin_with(options)` for explicit transaction settings. The guard
borrows the connection until commit or rollback and supports named savepoints.
Dropping an unfinished guard closes the connection so PostgreSQL rolls back the
transaction. A lost commit acknowledgment returns
`PostgresError::CommitOutcomeUnknown`.

A blocking migration preview can hold a read-only snapshot for its catalog queries.

```rust
use rowframe::Connection;
use rowframe::postgres::{IsolationLevel, TransactionOptions};

let options = TransactionOptions::new()
    .isolation_level(IsolationLevel::RepeatableRead)
    .read_only(true);
let mut tx = db.begin_with(options)?;
let tables: i64 = tx.query_scalar("SELECT count(*) FROM pg_catalog.pg_class", &[])?;
tx.rollback()?;
```

Async connections await `begin_with` and the guard's database operations.

### Execute PostgreSQL scripts

`batch_execute` sends SQL as one PostgreSQL simple query. PostgreSQL parses the
statement boundaries, including semicolons inside dollar-quoted routine bodies.
The connection discards any returned rows and waits for the server to finish the
exchange, including when a statement fails. Use `query` or `execute` for bind
parameters. PostgreSQL COPY streams are unsupported.

```rust
let mut tx = db.begin().await?;
tx.batch_execute(include_str!("db/migration.sql")).await?;
tx.commit().await?;
```

The blocking PostgreSQL connection provides the same method without
`.await`. Cancelling an in-flight async call closes the connection.

## Pooled result buffers

Async PostgreSQL connections can take a `BufferPool` in place of a borrowed
`Vec<u8>`. Each physical connection reuses its receive buffer while results
borrow it. Call `take_buffer()?` to move the buffer into a `PooledResponse`
without copying rows. You can keep reading that response after the connection
runs another query or closes. When there are no rows, `take_buffer()?` returns
an empty response and leaves the receive buffer on the connection for reuse.

The default `postgres-buffer-pool` feature lets dropped responses return
their storage to the connection that received them. With
`default-features = false`, add `postgres-buffer-pool` explicitly to enable
recycling. Without it, detached buffers are freed on drop and the connection
allocates a replacement when needed. `BufferPool` then supplies just the
initial capacity. Deadpool and detached results work in either configuration.

```rust
use rowframe::postgres::{BufferPool, PooledPostgresConnection, PostgresFormat};

let buffers = BufferPool::with_capacity_limit(8, 64 * 1024, 512 * 1024);
let mut db = PooledPostgresConnection::connect_tls(
    (host, 5432), host, credentials, &tls, buffers.clone(),
).await?;
let first = db.query_raw("SELECT 1::bigint", &[], PostgresFormat::Binary).await?
    .take_buffer()?;
let _second = db.query_raw("SELECT 2::bigint", &[], PostgresFormat::Binary).await?;
let value: i64 = first.rows().next().unwrap().fields().next().unwrap()?.try_into()?;
assert_eq!(value, 1);
drop(first); // Its buffer can now be reused by this connection.
```

With recycling enabled, the example lets connections sharing the handle cache
up to eight buffers with a combined capacity of 512 KiB. Each connection has
one slot. New buffers start at 64 KiB. A slot keeps its budget reservation
while its buffer is in use so it can take the buffer back without consulting
the shared limits. When a buffer grows and its new capacity would exceed the
budget, Rowframe frees it on return. Live results can grow to fit their
queries. `BufferPool::new` applies only the count limit. A zero count disables
detached buffer caching.

## Deadpool connections

Enable `postgres-deadpool` and add `deadpool = "0.13"` to your application's
dependencies. For TLS, also enable `postgres-async-tls`. The factory opens
each physical connection with its own receive buffer. With recycling enabled,
a cloned `BufferPool` handle shares the cache budget across connections.

```rust
use deadpool::managed::Pool;
use rowframe::postgres::deadpool::PostgresManager;
use rowframe::postgres::{BufferPool, PooledPostgresConnection, PostgresCredentials, PostgresFormat};

let buffers = BufferPool::with_capacity_limit(16, 64 * 1024, 1024 * 1024);
let manager = PostgresManager::new(move || {
    PooledPostgresConnection::connect_tcp(
        "127.0.0.1:5432",
        PostgresCredentials { user: "app", database: "app", password: None },
        buffers.clone(),
    )
});
let pool = Pool::builder(manager).max_size(16).build()?;

let response = {
    let mut conn = pool.get().await?;
    conn.query_raw("SELECT 42::bigint", &[], PostgresFormat::Binary).await?
        .take_buffer()?
}; // The connection returns to Deadpool. The response keeps its buffer.
```

For Aurora, use `PooledPostgresConnection::connect_tls` in the factory with the endpoint hostname and RDS CA bundle. If you use IAM authentication, obtain a token inside the factory for each new physical connection.

On checkout, the default `Recycling::Fast` checks the last `ReadyForQuery` status locally. Deadpool replaces connections that are closed or still in an open or failed transaction. Commit or roll back before releasing a checkout to end the transaction promptly. Reuse adds no network round trip, so a remote disconnect can surface on the next query. Session settings, temporary tables, and prepared statements persist across checkouts. Use transaction-local settings when they should expire at commit or rollback.

Set `manager.with_recycling(Recycling::Reset)` to run `DISCARD ALL` on reused connections. That adds one round trip and clears session state, including prepared statements.

Use `Recycling::Verify` for a one-round-trip PostgreSQL Sync check that
preserves session settings and prepared statements. Set `with_max_lifetime`
and `with_idle_timeout` to expire connections at checkout. The idle timeout
uses Deadpool's last checkout timestamp, which includes time spent checked out.

## Build and test

On Unix, the minimal build (`--no-default-features`) includes the blocking
PostgreSQL client with peer or trust authentication over a Unix socket.
The `postgres` feature remains available for existing manifests. The default
features enable TCP connections and async receive-buffer recycling. On platforms
without Unix sockets, keep `postgres-tcp` enabled or choose a feature that
includes it.

Run these commands from the `rowframe` directory.

```sh
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
```

The live PostgreSQL test requires an account that can create temporary tables. To run it, set `ROWFRAME_PG_SOCKET` to the full socket filename, and set `ROWFRAME_PG_USER` and `ROWFRAME_PG_DATABASE`.

```sh
cargo test --all-features --test behavior postgres_results_and_buffer_reuse -- --ignored --exact
```

The opt-in network tests use `ROWFRAME_PG_TCP` (`host:port`), `ROWFRAME_PG_USER`, `ROWFRAME_PG_DATABASE`, and `ROWFRAME_PG_PASSWORD`. For TLS, also set `ROWFRAME_PG_TLS_NAME` to the certificate hostname and `ROWFRAME_PG_CA` to a PEM CA file. `ROWFRAME_PG_WRONG_CA` can point to a separate valid root to exercise trust rejection. Run the TLS cases alone against a server that requires encryption.

```sh
cargo test --features postgres-async-tls --test network tls -- --ignored
```

## License

This crate is licensed under [Zero-Clause BSD (0BSD)](https://opensource.org/license/0bsd).
The full text is in `LICENSE`.
