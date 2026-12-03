# rowframe

A Rust client for PostgreSQL and SQLite with borrowed rows and reusable result storage. Direct connections take a `&mut Vec<u8>`. Query results borrow that vector, and its capacity is reused on the next execution.

PostgreSQL reads response frames directly into the vector. Each column can use the server’s binary or text format. SQLite writes the same row layout as it steps through the statement, copying text and blobs once into the vector. Both use the same sequential row and field iterators. The query and iteration path over Unix sockets and plain TCP allocates nothing once the vector has sufficient capacity. TLS uses rustls transport buffers, and iterating the resulting fields borrows the same receive vector. SQLite manages its own internal memory.

## Usage

```rust
use rowframe::{ColumnType, Connection, Param, ParamType};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut buffer = Vec::with_capacity(64 * 1024);
    let mut db = Connection::sqlite(":memory:", &mut buffer)?;
    let layout = [ColumnType::I64];

    let mut statement = db.prepare("SELECT ?1", &[ParamType::BigInt], &layout)?;
    let response = statement.query(&[Param::I64(42)])?;
    for row in response.rows() {
        for field in row.fields() {
            let value: i64 = field?.try_into()?;
            assert_eq!(value, 42);
        }
    }
    Ok(())
}
```

For a one-off query, use `db.query(sql, params, columns)`. For PostgreSQL, use `Connection::postgres(socket_path, user, database, &mut buffer)` and PostgreSQL placeholders such as `$1`. `socket_path` is the full Unix socket filename. Both paths return the same `Response`. An active response borrows the buffer. An active prepared statement holds the connection until the statement is dropped.

The same `Param` values can be bound to either backend. Use each backend’s SQL and placeholder syntax. SQLite's declared layouts are `I64` for `INTEGER`, `F64` for `REAL`, `Text`, and `Blob`. PostgreSQL raw queries read the result shape from the wire.

## Reading fields

The type on the left side of `try_into()` determines how a field is interpreted. Scalar conversions return values. `&str` and `&[u8]` borrow the result buffer. Use `Option<T>` to keep SQL `NULL`, or `field.as_bytes()` to inspect the original wire bytes as an `Option<&[u8]>`.

```rust
let response = db.query_raw("SELECT id, label FROM items", &[], PostgresFormat::Binary)?;
for row in response.rows() {
    let mut fields = row.fields();
    let id: i64 = fields.next().expect("id column")?.try_into()?;
    let label: Option<&str> = fields.next().expect("label column")?.try_into()?;
}
```

The conversions interpret PostgreSQL's binary or text encoding and check the byte width or textual representation. They use the requested Rust type and the bytes, since the query skips `Describe`. Choose a Rust type that matches the SQL expression. Binary `SMALLINT`, `INTEGER`, and `BIGINT` can all be read into an `i64`. A PostgreSQL UUID converts to `u128` in either encoding. Byte slices borrow the wire bytes, so request binary format to read a `BYTEA` payload directly.

## PostgreSQL formats and parameters

Use `PostgresFormat::Text` for unknown result types, including types with text-only output. Use `PostgresFormat::Binary` for native binary values. If a query needs both, pass `PostgresFormats::PerColumn(&formats)` to `query_raw` or `prepare_raw`. These calls borrow fields directly from the response.

Both preparation methods take a slice of `ParamType` values. `ParamType::Infer` lets PostgreSQL infer the type from the SQL. `ParamType` is a transparent wrapper around PostgreSQL's 32-bit OID. Its named constants cover built-in catalog types, including arrays and ranges. For extension and user-defined types, use `ParamType::from_oid(oid)` with the OID from the connected database.

```rust
let types = [ParamType::BigInt, ParamType::Text];
let params = [Param::I64(42), Param::Text("O'Brien")];
let mut pg = postgres.prepare_raw("SELECT $1, $2", &types, PostgresFormat::Binary)?;
let mut sq = sqlite.prepare("SELECT ?1, ?2", &types, &[ColumnType::I64, ColumnType::Text])?;
let pg_response = pg.query(&params)?;
let sqlite_response = sq.query(&params)?;
```

Use `Param::TypedText { ty: ParamType::Uuid, value: Some(uuid_text) }` or `Param::TypedBinary` for types with application-supplied encoding. PostgreSQL uses the named type and input format. SQLite binds typed text as `TEXT` and typed binary as `BLOB`. Both accept `None` as a typed `NULL`. SQLite binds the small and large integers and booleans as `INTEGER` and both float widths as `REAL`.

## PostgreSQL over TCP and TLS

Enable the features for the transport you use.

| Cargo feature | Entry points |
| --- | --- |
| `postgres-tcp` | `Connection::postgres_tcp` |
| `postgres-async` | `AsyncPostgresConnection::connect_tcp` and `connect_unix` on Unix |
| `postgres-tls` | `Connection::postgres_tls` with rustls |
| `postgres-async-tls` | `AsyncPostgresConnection::connect_tls` with Tokio and rustls |

The async connection and prepared statement use the same `Param`, `ParamType`, and borrowed result types. Await one exchange per connection. If a query or prepare future is dropped after its exchange starts, the connection closes and the next exchange requires a reconnect. Use independent connections for concurrent queries.

### Aurora PostgreSQL

Use the AWS-provided cluster or instance endpoint as the host and certificate name. Pass the AWS [RDS CA bundle](https://docs.aws.amazon.com/AmazonRDS/latest/AuroraUserGuide/UsingWithRDS.SSL.html) to `PostgresTlsConfig::from_pem`. This config validates the server's certificate chain and hostname, equivalent to `verify-full` with the supplied roots. The TLS constructors require a successful TLS handshake.

```rust
use rowframe::{AsyncPostgresConnection, PostgresCredentials, PostgresFormat, PostgresTlsConfig};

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

## Pooled result buffers

Async PostgreSQL connections can take a shared `BufferPool` in place of a borrowed `Vec<u8>`. A `PooledResponse` owns its buffer lease. Rows and fields borrow the response, so you can keep reading old results while the connection runs another query or after it closes.

```rust
use rowframe::{BufferPool, PooledPostgresConnection, PostgresFormat};

let buffers = BufferPool::with_capacity_limit(8, 64 * 1024, 512 * 1024);
let mut db = PooledPostgresConnection::connect_tls(
    (host, 5432), host, credentials, &tls, buffers.clone(),
).await?;
let first = db.query_raw("SELECT 1::bigint", &[], PostgresFormat::Binary).await?;
let second = db.query_raw("SELECT 2::bigint", &[], PostgresFormat::Binary).await?;
let value: i64 = first.rows().next().unwrap().fields().next().unwrap()?.try_into()?;
assert_eq!(value, 1);
drop(first); // Its buffer can now be used by another query.
```

The example caches up to eight idle buffers with a combined capacity of 512 KiB. New buffers start at 64 KiB. If keeping a returned buffer would exceed either limit, the pool frees it. The byte budget applies to idle storage, so live results can grow to fit their queries. `BufferPool::new` applies only the count limit. Clone the pool handle to share it across connections.

## Deadpool connections

Enable `postgres-deadpool` and add `deadpool = "0.13"` to your application's dependencies. For TLS, also enable `postgres-async-tls`. The factory opens a new physical connection and shares the same result buffer pool across sockets.

```rust
use deadpool::managed::Pool;
use rowframe::deadpool::PostgresManager;
use rowframe::{BufferPool, PooledPostgresConnection, PostgresCredentials, PostgresFormat};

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
}; // The connection returns to Deadpool. The response keeps its buffer.
```

For Aurora, use `PooledPostgresConnection::connect_tls` in the factory with the endpoint hostname and RDS CA bundle. If you use IAM authentication, obtain a token inside the factory for each new physical connection.

On checkout, the default `Recycling::Fast` checks the last `ReadyForQuery` status locally. Deadpool replaces connections that are closed or still in an open or failed transaction. Commit or roll back before releasing a checkout to end the transaction promptly. Reuse adds no network round trip, so a remote disconnect can surface on the next query. Session settings, temporary tables, and prepared statements persist across checkouts. Use transaction-local settings when they should expire at commit or rollback.

Set `manager.with_recycling(Recycling::Reset)` to run `DISCARD ALL` on reused connections. That adds one round trip and clears session state, including prepared statements.

## Build and test

The `postgres` and `sqlite` Cargo features are enabled by default. The local blocking PostgreSQL constructor uses a Unix socket with peer or trust authentication. SQLite links the system `libsqlite3`. Enable just one backend with `--no-default-features --features postgres` or `--no-default-features --features sqlite`.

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
