# rowframe_query

Write SQL in Rust and check it against a schema file at compile time. The
`query_row` macro generates a struct and async methods for PostgreSQL. Text,
bytes, and JSON borrow the response by default.

[Query guide and API](https://docs.rs/rowframe_query/) · [Macro syntax](https://docs.rs/rowframe_query_macros/) · [Examples](https://github.com/h-i-v-e/rowframe/tree/main/rowframe_query/examples)

## Check your first query

Add the crate to your application's `Cargo.toml`.

```toml
[dependencies]
rowframe_query = "0.2"
```

Create `db/schema.sql` in the same directory as that manifest.

```sql
CREATE TABLE account (
    id bigint PRIMARY KEY,
    email text
);
```

Declare the query in `src/lib.rs`. Run `cargo check` to validate the query
and the Rust code that uses the generated fields. Compilation reads the local
schema and works without a running database.

```rust
use rowframe_query::{Error, QueryExecutor, query_row};

#[query_row(
    queries(by_id(id: i64) = "SELECT id, email FROM account WHERE id = $1"),
)]
pub struct Account;

pub async fn print_email(db: &mut impl QueryExecutor, id: i64) -> Result<(), Error> {
    if let Some(row) = Account::by_id(db, id).await? {
        let account = row.project()?;
        println!("{} {}", account.id, account.email.unwrap_or("(no email)"));
    }
    Ok(())
}
```

The primary key limits the lookup to one row. An absent account yields
`None`. A matching account with SQL `NULL` in the email column has
`account.email == None`. The borrowed `&str` stays valid while you retain
the response.

## Try the example

Run the [checked query example](https://github.com/h-i-v-e/rowframe/blob/main/rowframe_query/examples/checked_query.rs)
from the repository root. With both connection variables unset, it checks a query
from a separate SQL file and prints an example of the generated row type.

```sh
cargo run -p rowframe_query --example checked_query
```

To exercise the same query on local PostgreSQL, set `ROWFRAME_PG_TCP` to
a loopback address such as `127.0.0.1:5432`, set `ROWFRAME_PG_USER` and
`ROWFRAME_PG_DATABASE`, and supply `ROWFRAME_PG_PASSWORD` if needed.
On Unix, leave `ROWFRAME_PG_TCP` unset and set `ROWFRAME_PG_SOCKET` to the
full socket filename to use a local Unix socket. The example creates a
temporary table in that session.

## Look up a set of IDs

With the `postgres-array` feature, a generated method can borrow the caller’s
slice and bind it as one binary array. This example uses the schema above.

```rust
#[rowframe_query::query_row(queries(
    by_ids(ids: &[i64]) = "SELECT id, email FROM account WHERE id = ANY($1) ORDER BY id",
))]
pub struct Accounts;
```

Call `Accounts::by_ids(db, &[7, 9, 12]).await?` and iterate the returned
`rows()`. Repeated IDs match a given account once. Missing IDs yield no row.
For separate results per request, use a prepared statement pipeline.

## Other query shapes

- A many-row result decodes rows as you iterate. Use `-> batches` to fetch
  a bounded number of rows at a time.
- Use `owned` to keep strings or bytes after releasing the response.
- Use `scalar` for a single result column. Commands without `RETURNING`
  report the affected row count.
- Use `#[derive(FromRow)]` to decode a known layout for dynamic SQL, or
  `#[derive(PgEnum)]` to map PostgreSQL labels to Rust variants.

For local database tests, see the [contributor guide](https://github.com/h-i-v-e/rowframe/blob/main/CONTRIBUTING.md#database-tests).

## License

This crate is licensed under [Zero-Clause BSD (0BSD)](https://opensource.org/license/0bsd).
The full text is in `LICENSE`.
