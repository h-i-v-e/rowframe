# rowframe

Read PostgreSQL rows from a reusable buffer in blocking or async Rust.
Borrow a text or byte field for the lifetime of a response, or decode an
owned value when it needs to live beyond the next query.

[API reference](https://docs.rs/rowframe/) · [Driver guide](https://github.com/h-i-v-e/rowframe/blob/main/rowframe/GUIDE.md) · [Examples](https://github.com/h-i-v-e/rowframe/tree/main/rowframe/examples)

## Read a borrowed field

Add the client to your application's `Cargo.toml`.

```toml
[dependencies]
rowframe = "0.1"
```

This function accepts an open connection. The query needs no application tables.

```rust
use rowframe::{Connection, Error, postgres::PostgresConnection};

pub fn print_names(db: &mut PostgresConnection<'_>) -> Result<(), Error> {
    let response = db.query("SELECT $1::int, $2::text", &[&42_i32, &"Ada"])?;
    for row in response.rows() {
        row.require_field_count(2)?;
        let mut fields = row.fields();
        let id: i32 = fields.decode_next()?;
        let name: &str = fields.decode_next()?;
        println!("{id} {name}");
    }
    Ok(())
}
```

The server returns two columns in order. `name` borrows UTF-8 bytes from the
response. Use `Option<&str>` for nullable text and `String` for an owned copy.

## Run against local PostgreSQL

From the repository root, point the [borrowed rows example](https://github.com/h-i-v-e/rowframe/blob/main/rowframe/examples/borrowed_rows.rs)
at a local role and database. Set `ROWFRAME_PG_PASSWORD` separately if required.

```sh
export ROWFRAME_PG_TCP=127.0.0.1:5432
export ROWFRAME_PG_USER=postgres
export ROWFRAME_PG_DATABASE=postgres
cargo run -p rowframe --example borrowed_rows
```

On Unix, unset `ROWFRAME_PG_TCP` and set `ROWFRAME_PG_SOCKET` to the full
socket filename to use local peer or trust authentication. For example,
`export ROWFRAME_PG_SOCKET=/var/run/postgresql/.s.PGSQL.5432`.

The example accepts loopback TCP or a Unix socket. It reads a nullable value,
then runs another query using the same buffer. For a remote database, use
`connect_tls` with a trusted CA and the server hostname.

## Choose a feature

| Need | Feature |
| --- | --- |
| Blocking TCP | `postgres-tcp` (default) |
| Tokio connections, pipelines, transactions, notifications and batches | `postgres-async` |
| Connection options from a URL | `postgres-config` |
| Verified TLS | `postgres-tls` or `postgres-async-tls` |
| Recycle async result buffers | `postgres-buffer-pool` (default) |
| Pool physical connections | `postgres-deadpool` |
| Additional codecs | `uuid`, `chrono`, `decimal`, `json`, `postgres-array`, `postgres-interval`, `postgres-postgis` |

On Unix, disabling default features leaves a blocking Unix socket client.
Other platforms require TCP. For compile-time SQL checking and generated
row types, see [rowframe_query](https://docs.rs/rowframe_query/).

For local database tests, see the [contributor guide](https://github.com/h-i-v-e/rowframe/blob/main/CONTRIBUTING.md#database-tests).

## License

This crate is licensed under [Zero-Clause BSD (0BSD)](https://opensource.org/license/0bsd).
The full text is in `LICENSE`.
