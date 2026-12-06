# rowframe-query

Generate Rust row types and async PostgreSQL methods from SQL and a
`schema_conform` schema. Each method returns a `rowframe::TypedResponse`.
Await the query to receive the buffered response, then iterate to decode rows.
Text and byte fields borrow the response.

## Declare queries

Put the PostgreSQL DDL in `db/schema.sql`, relative to the declaring crate's
`Cargo.toml`. For example:

```sql
CREATE TABLE account (
    id bigint PRIMARY KEY,
    email text
);
```

Use `#[query_row]` on a unit or empty braced struct:

```ignore
use rowframe_query::query_row;

#[query_row(
    queries(
        all = "SELECT id, email FROM account ORDER BY id",
        by_id(id: i64) = file("db/queries/account_by_id.sql"),
    ),
)]
#[derive(Debug)]
pub struct Account;
```

The file `db/queries/account_by_id.sql` can contain:

```sql
SELECT id, email FROM account WHERE id = $1
```

Declare Rust parameters in PostgreSQL placeholder order. Repeated uses of a
placeholder bind the same argument. Query output names become fields. Give
computed columns and ambiguous output names explicit aliases. Each query on
the struct must return the same names and compatible types in the same order.
A field becomes `Option<T>` if any query can return NULL for it, including
when analysis leaves nullability unknown.

The built-in result mappings cover PostgreSQL integers, floats, booleans,
text and character types, `bytea`, and UUIDs (as `u128`). Use a SQL cast for
other result types. Query arguments support the integer, float, boolean,
text, and byte types understood by `rowframe`, including `Option<T>`.

Use `schema = "migrations/schema.sql"` to override the default schema path.
Relative paths resolve against the declaring crate's manifest directory. Cargo
tracks the schema and query files.
The checked SQL and schema are read at compile time. The database used for
execution should match the declared schema.

```ignore
let accounts = Account::by_id(&mut conn, 42).await?;
for account in accounts.rows() {
    let account = account?;
    println!("{} {:?}", account.id, account.email);
}
```

This example generates `Account<'row>` with `id: i64` and
`email: Option<&'row str>`. The re-exported `#[derive(rowframe_query::FromRow)]`
also works on manually declared structs decoded by field order.

## Connections

- `rowframe::postgres::AsyncPostgresConnection` returns a response borrowing
  the connection's receive buffer.
- `rowframe::postgres::PooledPostgresConnection` transfers its buffer lease to
  the response. The connection can run another query or return to Deadpool
  while the response is live. Pass a Deadpool checkout as `&mut *checkout`.
- The `postgres-async-tls` and `postgres-deadpool` features enable the
  corresponding transports and pool integration in `rowframe`.

## SQLite unit tests

Enable `sqlite-test` and pass an in-memory
`rowframe::sqlite::SqliteConnection` to the same generated methods. Run it on a
current-thread test runtime. The SQLite adapter executes the synchronous query
inline, then the normal positional decoder reads the results. Fixture output
names, order, and storage classes are trusted. A fixture with an incompatible
value can yield a decode error or an unexpected value.

Use `sqlite_queries` for dialect-specific SQL, including numeric `?N`
placeholders when a PostgreSQL query references its bind slots out of order:

```ignore
#[rowframe_query::query_row(
    queries(by_id(id: i64) = file("db/queries/account_by_id.sql")),
    sqlite_queries(by_id = "SELECT id, email FROM account WHERE id = ?1"),
)]
pub struct Account;
```

An override can also use `file("...")`. Without an override, SQLite receives
the PostgreSQL SQL as written. SQLite's native integer and real encodings use
eight bytes. Choose fixture expressions and projections compatible with the
shared row decoder when testing PostgreSQL booleans or single-precision reals.

## Local dependencies

This workspace uses the sibling `rowframe` and `schema_conform` directories.
`schema_conform` carries compile-time query analysis and `rowframe` carries
runtime connections, result storage, and field decoding. Add it to a consuming
crate with a path dependency.

```toml
[dependencies]
rowframe-query = { path = "/Volumes/2TB/rowframe-query" }
```

## Tests

Run the workspace tests with `cargo test --workspace --all-features`. To run the
live PostgreSQL integration test, set `ROWFRAME_QUERY_TEST_PG_ADDR` to the
address of a disposable PostgreSQL server with a `rowframe_query` database
and user. The test reads `ROWFRAME_QUERY_TEST_PG_PASSWORD` when it is set.

```sh
cargo test --test queries postgres_generated_queries -- --ignored
```
