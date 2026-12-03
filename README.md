# rowframe

A blocking Rust client for PostgreSQL and SQLite with borrowed rows and reusable result storage. Pass a `&mut Vec<u8>` when opening a connection. Query results borrow that vector, and its capacity is reused on the next execution.

PostgreSQL reads response frames directly into the vector. Each column can use the server’s binary or text format. SQLite writes the same row layout as it steps through the statement, copying text and blobs once into the vector. Both use the same sequential row and field iterators. The Rust query and iteration path allocates nothing when the vector already has sufficient capacity. SQLite manages its own internal memory.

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

## Build and test

The `postgres` and `sqlite` Cargo features are enabled by default. PostgreSQL uses a local Unix socket with peer or trust authentication. SQLite links the system `libsqlite3`. Enable just one backend with `--no-default-features --features postgres` or `--no-default-features --features sqlite`.

```sh
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
```

The live PostgreSQL test requires an account that can create temporary tables. To run it, set `ROWFRAME_PG_SOCKET` to the full socket filename, and set `ROWFRAME_PG_USER` and `ROWFRAME_PG_DATABASE`.

```sh
cargo test --all-features --test behavior postgres_results_and_buffer_reuse -- --ignored --exact
```
