# Rowframe

Rowframe is a PostgreSQL client for Rust. It reads rows from reusable response
buffers, so a query can return text and bytes without allocating a separate
string or vector for each field.

| Project | What it does |
| --- | --- |
| [`rowframe`](rowframe/) | Run blocking or async PostgreSQL queries, borrow fields, and read large results in batches. |
| [`rowframe_query`](rowframe_query/) | Check SQL against a local schema at compile time and generate typed async methods. The [procedural macros](rowframe_query/macros/) are re-exported by this crate. |
| [`schema_conform`](schema_conform/) | Compare a database with a desired schema and apply migrations for PostgreSQL, SQLite or MariaDB. It also provides offline SQL analysis. |

## Check a query without a running database

Add the query crate to your application's `Cargo.toml` to try the current source.

```toml
[dependencies]
rowframe_query = { git = "https://github.com/h-i-v-e/rowframe.git" }
```

Create `db/schema.sql` next to your application's `Cargo.toml`.

```sql
CREATE TABLE account (
    id bigint PRIMARY KEY,
    email text
);
```

Declare the query in Rust. The macro reads the schema during compilation.
The generated method can run on a connection or inside a transaction.

```rust
use rowframe_query::{Error, QueryExecutor, query_row};

#[query_row(
    queries(by_id(id: i64) = "SELECT id, email FROM account WHERE id = $1"),
)]
pub struct Account;

pub async fn print_account(db: &mut impl QueryExecutor, id: i64) -> Result<(), Error> {
    if let Some(row) = Account::by_id(db, id).await? {
        let account = row.project()?;
        println!("{} {}", account.id, account.email.unwrap_or("(no email)"));
    }
    Ok(())
}
```

The primary key limits the result to one row. The outer `Option` tells you
whether that row exists. Inside the row, `email: Option<&str>` distinguishes
SQL `NULL` from a string borrowed from the response.

## Build and test

All four crates support Rust 1.89 or newer. The driver includes TCP by
default. On Unix, disabling its default features gives a blocking socket client
with no external dependencies.

Run these commands from the repository root. The examples run without a server
when `ROWFRAME_PG_TCP` is unset.

```sh
cargo test --locked --workspace --all-features
cargo doc --locked --workspace --all-features --no-deps
cargo run --locked -p rowframe_query --example checked_query
cargo run --locked -p schema_conform --no-default-features --features sqlite --example reconcile_sqlite
```

To run a query against PostgreSQL, see the [borrowed rows example](rowframe/README.md#run-against-local-postgresql).
The [contributor guide](CONTRIBUTING.md#database-tests) covers live database tests.
The [PostgreSQL benchmarks](rowframe_query/benchmarks/postgres/) have a
separate workspace so the comparison clients stay out of library builds.

See the [changelog](CHANGELOG.md) for release notes, the [release guide](RELEASING.md)
for publication steps and the [security policy](SECURITY.md) to report a vulnerability.

## License

The original code is available under [Zero-Clause BSD](LICENSE).
The generated PostgreSQL catalog data in `schema_conform` carries the
[PostgreSQL license and copyright notice](schema_conform/src/query/postgres/catalog/COPYRIGHT).
