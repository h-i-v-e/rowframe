# rowframe_query

Generate Rust row types and async PostgreSQL methods from SQL checked against
a `schema_conform` schema. Queries proven to return at most one row have an
optional result. Many-row queries return a `rowframe::TypedResponse` and decode
rows as you iterate. By default, text, bytes, and JSON borrow the response.

## Getting started

```toml
[dependencies]
rowframe_query = "0.2"
```

Import [`query_row`] to check SQL and generate methods. Use
[`FromRow`](derive@FromRow) for a struct whose layout you already know, or
[`PgEnum`] to map PostgreSQL labels to Rust variants. Pass a mutable
[`QueryExecutor`] to a generated method. The runtime is re-exported as
[`rowframe`], including its PostgreSQL connections.

| SQL result | Default Rust interface |
| --- | --- |
| Several rows possible | [`TypedResponse`] with fallible, lazy `rows()` |
| At most one row with borrowed fields | `Option<SingleRow<…>>` with [`SingleRow::project`] |
| At most one owned row | `Option<Record>` |
| Command without `RETURNING` | [`ExecuteResult`] with the affected-row count |
| Explicit `-> batches` | [`TypedPostgresRowBatches`] that borrows the connection |

## Declare queries

By default the macro reads `db/schema.sql` relative to the declaring crate's
`Cargo.toml`. The examples below use `examples/db/schema.sql` in the
source distribution. To follow along in your own crate, create that file
relative to your manifest or omit `schema = ...` and use the default path.
The first query needs only this table.

```sql
CREATE TABLE account (
    id bigint PRIMARY KEY,
    email text
);
```

Apply `#[query_row]` to a unit or empty braced struct.

```rust
use rowframe_query::query_row;

#[query_row(
    schema = "examples/db/schema.sql",
    queries(
        all = "SELECT id, email FROM account ORDER BY id",
        by_id(id: i64) = file("examples/db/queries/account_by_id.sql"),
    ),
)]
#[derive(Debug)]
pub struct Account;
```

Save this query in `examples/db/queries/account_by_id.sql`.

```sql
SELECT id, email FROM account WHERE id = $1
```

Use `concat!` to assemble a statement from string literals and `file(...)`
fragments. For example, if `examples/db/queries/account_projection.sql` contains
`SELECT id, email FROM account`, write:

```rust
# use rowframe_query::query_row;
#[query_row(
    schema = "examples/db/schema.sql",
    queries(
        by_id(id: i64) = concat!(
            file("examples/db/queries/account_projection.sql"),
            " WHERE id = $1",
        ),
    ),
)]
pub struct Account;
```

The parts are joined verbatim. Include any spaces or newlines your SQL needs.
Nested `concat!` calls work too. Each file is tracked relative to the declaring
crate's manifest directory. The PostgreSQL schema checks and result inference
use the assembled SQL.

Declare shared SQL constants in `fragments(...)` and use their names in
several queries:

```rust
# use rowframe_query::query_row;
#[query_row(
    schema = "examples/db/schema.sql",
    fragments(ACCOUNT_SELECT = "SELECT id, email FROM account"),
    queries(
        by_id(id: i64) = concat!(ACCOUNT_SELECT, " WHERE id = $1"),
        by_email(email: &str) = concat!(ACCOUNT_SELECT, " WHERE email = $1"),
    ),
)]
pub struct Account;
```

Fragment names are scoped to the `query_row` declaration and can supply the
entire query. A fragment can be a literal, a `file(...)`, or a `concat!`
expression using other fragments.

Declare Rust parameters in PostgreSQL placeholder order. Repeated uses of a
placeholder bind the same argument. Query output names become fields. Give
computed columns and ambiguous output names explicit aliases. Each query on
the struct must return the same names and compatible types in the same order.
A field becomes `Option<T>` if any query can return NULL for it, including
when analysis leaves nullability unknown.

The built-in result mappings cover PostgreSQL integers, floats, booleans,
text and character types, `bytea`, and UUIDs. Query arguments
support the primitive codecs understood by `rowframe`, including `Option<T>`.
Optional features and explicit type mappings extend this list.

Cargo tracks `db/schema.sql` and any referenced SQL query files. A change to
the schema triggers fresh analysis during compilation. The DDL is sufficient for
this workflow, including for projects that depend on a published crate.

When `db/schema.sql` is absent, the macro reads `db/query-catalog.json` if
present. A catalog snapshot is useful for metadata supplied by an installed
database, such as view columns. It can be exported using
`schema_conform::postgres::export_query_catalog` from Rust. Compilation reads
the exported file offline. The macro depends on the `postgres-offline` feature
of `schema_conform`, so compiling queries does not pull in a database driver.
The compiler shares up to eight parsed schemas across declarations. Each
declaration tracks its own file, even when two files have identical contents.

If you start with the default catalog and later add `db/schema.sql`, stable
Cargo may reuse the previous build because the new file was absent when the
macro ran. To detect that switch automatically, add this line to `main` in
your application's `build.rs` to watch the directory.

```rust
println!("cargo::rerun-if-changed=db");
```

Use `schema = "migrations/schema.sql"` or `catalog = "snapshots/postgres.json"`
to select an explicit input. Paths are relative to the declaring crate's
`Cargo.toml`. With `postgres-postgis`, the macro recognizes core PostGIS
types. It infers borrowing geometry and geography fields. Use `types(...)`
to choose a different codec, such as an application type implementing
`rowframe::FromSql` and `rowframe::postgres::ToSql`.

The first declaration generates `Account<'row>` with `id: i64` and
`email: Option<&'row str>`. The re-exported `#[derive(rowframe_query::FromRow)]`
also works on manually declared structs decoded by field order.

## Commands and transactions

`INSERT`, `UPDATE`, and `DELETE` without `RETURNING` generate methods that
return `ExecuteResult`. Commands can share a declaration with row queries.
The row queries determine the fields on the generated struct.

```no_run
#[rowframe_query::query_row(
    schema = "examples/db/schema.sql",
    queries(
        by_id(id: i64) = "SELECT id, email FROM account WHERE id = $1",
        set_email(id: i64, email: &str) = "UPDATE account SET email = $2 WHERE id = $1",
    ),
)]
pub struct Account;

# async fn example(
#     mut conn: rowframe_query::rowframe::postgres::PooledPostgresConnection<tokio::net::TcpStream>,
# ) -> Result<(), Box<dyn std::error::Error>> {
let mut tx = conn.begin().await?;
let updated = Account::set_email(&mut tx, 42, "ada@example.test")
    .await?
    .rows_affected();
tx.commit().await?;
# Ok(())
# }
```

For a many-row result, `row_count()` walks the raw rows when called.
It skips field decoding. Serializing a result still visits each row once
without a separate count pass.

## SQL codecs

Generated and derived rows use `rowframe::FromSql` to decode fields. Bindings
use `rowframe::postgres::ToSql`. Built-in codecs for strings and bytes can
borrow directly from the response and `Option<T>` handles SQL NULL.

| Cargo feature | Additional Rust types |
| --- | --- |
| `uuid` | `uuid::Uuid` for UUID fields, scalar results, array elements and parameters |
| `chrono` | `NaiveDate`, `NaiveTime`, `NaiveDateTime`, and `DateTime<Utc>` |
| `decimal` | `rust_decimal::Decimal` for PostgreSQL `numeric` |
| `json` | `&'row serde_json::value::RawValue` for `json` and `jsonb`, or `Box<RawValue>` with `owned` |
| `postgres-array` | `rowframe::postgres::PgArray<T>` for binary arrays of supported built-in and mapped element types |
| `postgres-interval` | `rowframe::postgres::PgInterval` for binary `INTERVAL` values with independent months, days, and microseconds |
| `postgres-postgis` | `GeometryRef`, `GeographyRef`, `Box2d`, `Box3d`, and `GeometryDump` |
| `postgres-postgis-raster` | `RasterRef` and raster companion types |
| `postgres-postgis-topology` | Topology domains and composite types |

With `chrono`, a `timestamptz` parameter accepts `DateTime<Tz>` in any Chrono
time zone. This includes named fields and array elements. Results use
`DateTime<Utc>`. The encoder discards fractions of a microsecond.

Without the `uuid` feature, PostgreSQL UUIDs use `u128`. With the feature
enabled, generated code uses the re-export `rowframe::codec::Uuid`.
Use `types("uuid" => u128)` to keep the integer representation for a query,
or `columns(id => u128)` for a single output field.

The spatial features are opt-in. With `serde`, generated queries serialize
borrowed spatial fields directly from the response buffer. A query with a
text-only spatial result column uses text for that column and binary for
the remaining fields. Geometry arrays can borrow their elements from the row.
Arrays of types that require text, including native raster and bounding
boxes, currently require an explicit SQL conversion.

Use `GeometryRef::shape()` to inspect the concrete shape or a `types(...)`
mapping such as `types("public.geometry" => PolygonRef<'row>)` to require
one directly. Installations outside `public` can declare the PostGIS extension
schema in the DDL or use an exported query catalog. Catalogs exported with
extension ownership let the macro choose the codec automatically. Older
snapshots can continue to use explicit type mappings. Select from a view
included in such a catalog to expose the result types of PostGIS functions
outside the offline analyzer's built-in SQL signatures.

An inferred array projection uses `PgArray<Option<T>>` because each element
can be SQL NULL. Bind `PgArray<T>` or `PgArray<Option<T>>` when you need a specific shape. Array
dimensions and lower bounds remain available through the Rust value.

With the `json` feature, call `row.document.get()` to read the JSON text
returned by PostgreSQL without building a value tree. The same mapping
applies to scalar results and array elements. A nullable field distinguishes
SQL NULL (`None`) from JSON `null` (`Some(raw)` with `raw.get() == "null"`).
PostgreSQL normalizes `jsonb` before returning it. For a single borrowed
result, keep the `SingleRow` handle alive and call `project()?` to read it.

Import `JsonRawValue` and `JsonValue` from `rowframe_query::rowframe::codec`
for the re-exported Serde types. Parameters accept `&JsonRawValue`,
`Box<JsonRawValue>`, and `JsonValue`. To keep parsed `serde_json::Value`
fields, use `types("json" => JsonValue, "jsonb" => JsonValue)` or
`columns(document => JsonValue)` for one output column. This also lets the
row derive `PartialEq` and `Eq`, which `RawValue` does not implement.

Register an application type in `types(...)` to use it for query inputs and
outputs. Include its PostgreSQL declaration in the schema when the application
owns the type. The Rust type implements `FromSql` for reads and `ToSql` for
bindings. With the `serde` feature, a custom projected field also implements
`serde::Serialize` unless the projection skips it.

```rust
# #[derive(rowframe_query::PgEnum)]
# #[rowframe(name = "app.booking_state", rename_all = "snake_case")]
# pub enum BookingState { PendingReview, #[rowframe(rename = "ready")] Confirmed }
# #[cfg(feature = "serde")]
# impl serde::Serialize for BookingState {
#     fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
#         s.serialize_str(self.as_sql_label())
#     }
# }
# pub struct BookingFilter { pub state: BookingState }
#[rowframe_query::query_row(
    schema = "examples/db/schema.sql",
    types("app.booking_state" => BookingState),
    queries(
        by_state(filter: &BookingFilter) =
            "SELECT id, state FROM app.booking WHERE state = :state",
    ),
)]
pub struct Booking;
```

Use `columns(booking_state => BookingState)` to select a codec for a single
result field by its alias. The codec receives the type inferred from SQL, and
the projection still derives `Option<T>` from SQL nullability. Fields with
the same PostgreSQL type keep their own codecs unless explicitly selected.
Use `required(timezone)` to generate a non-optional field even when the
schema allows NULL. Decoding a NULL value in a required field returns
`Error::NullField`.

`PgEnum` derives `FromSql` and PostgreSQL `ToSql` for enums with unit variants.

```rust
#[derive(rowframe_query::PgEnum)]
#[rowframe(name = "app.booking_state", rename_all = "snake_case")]
enum BookingState {
    PendingReview,
    #[rowframe(rename = "ready")]
    Confirmed,
}
assert_eq!(BookingState::PendingReview.as_sql_label(), "pending_review");
assert!(matches!(BookingState::from_sql_label("ready"), Some(BookingState::Confirmed)));
assert!(BookingState::from_sql_label("unknown").is_none());
```

Use `name = "text"` for enums stored as text. Register a native enum in
`types(...)` for query inputs and array element codecs. Use `as_sql_label`
and `from_sql_label` to convert values outside a query. Add Serde derives
and any JSON renaming attributes on the enum where needed.

The macro checks the SQL type against the schema, and Rust checks that the
argument field uses the mapped codec. Built-in types use their known wire
types directly. Each query resolves a custom type once by schema and name,
even if it binds both the scalar and its array. The physical connection caches
both OIDs. Lookups in an open transaction use its current catalog because
transaction-local types can disappear on rollback.
For custom arrays, map the element type, such as `types("public.role_type" => Role)`.
A nullable PostGIS geography column projects as `Option<GeographyRef<'row>>`.
Use `GeographyRef::point()` to read a point's X and Y coordinates.
Custom decoders used with the manual `FromRow` derive implement `FromSql`.

## Named parameters from a struct

Pass a single struct argument to a query that uses `:field` placeholders.
Each name matches a Rust field and can appear more than once. Fields can be
declared in any order and the same struct can supply different queries.

```no_run
pub struct AccountFilter<'a> {
    pub id: i64,
    pub email: &'a str,
}

#[rowframe_query::query_row(
    schema = "examples/db/schema.sql",
    queries(by_email(filter: &AccountFilter<'_>) = "
        SELECT id, email FROM account
        WHERE id = :id AND email = :email
    "),
)]
pub struct Account;

# async fn example(
#     mut conn: rowframe_query::rowframe::postgres::PooledPostgresConnection<tokio::net::TcpStream>,
# ) -> Result<(), Box<dyn std::error::Error>> {
let filter = AccountFilter { id: 42, email: "ada@example.test" };
let result = Account::by_email(&mut conn, &filter).await?;
# Ok(())
# }
```

The macro infers PostgreSQL bind types from the SQL and schema at compile
time. Rust checks the corresponding field types. Use a cast such as
`CAST(:email AS text)` when
a placeholder has no type context. An `Option<T>` field binds SQL NULL
when it is `None`. Values are bound separately from the statement, and any
fields borrowed by the output come from the result buffer.

Named parameters also work in `file("...")` queries. Each query uses
either named fields or positional arguments. In a PostgreSQL array
subscript, parenthesize a named expression as in
`items[(:index)]` to distinguish it from a slice separator.

## Optional rows

`Account::by_id` is inferred to return at most one row because its `WHERE`
clause fixes the primary key. The same rule applies when a plain single-table
query fixes every column of a composite primary or unique key. Inner joins
with explicit `ON` predicates can prove the bound from either side when the
predicates fix a complete unique key on each table. A chain containing left
joins needs a unique lookup in the preserved input and at most one match at
each subsequent join. For example, a lookup on `account.id` stays optional when it left
joins `profile` on `profile.account_id = account.id` and `profile.account_id`
is unique.

A literal `LIMIT 1` or `FETCH FIRST 1 ROW ONLY` also proves the bound. Queries
without a proven bound, such as `Account::all`, return a typed response.

```no_run
# #[rowframe_query::query_row(
#     schema = "examples/db/schema.sql",
#     queries(
#         all = "SELECT id, email FROM account ORDER BY id",
#         by_id(id: i64) = "SELECT id, email FROM account WHERE id = $1",
#     ),
# )]
# struct Account;
# async fn example(
#     mut conn: rowframe_query::rowframe::postgres::PooledPostgresConnection<tokio::net::TcpStream>,
# ) -> Result<(), Box<dyn std::error::Error>> {
if let Some(row) = Account::by_id(&mut conn, 42).await? {
    let account = row.project()?;
    println!("{} {:?}", account.id, account.email);
}

let accounts = Account::all(&mut conn).await?;
for account in accounts.rows() {
    let account = account?;
    println!("{} {:?}", account.id, account.email);
}
# Ok(())
# }
```

The optional response holds the buffer for a borrowed row. A struct with only
owned fields returns `Result<Option<Self>, rowframe::Error>` directly. Use the
`owned` flag on `#[query_row]` to generate `String`, `Vec<u8>`, and
`Box<JsonRawValue>` fields for text, bytes, and JSON so the result can
outlive the response buffer.

```no_run
#[rowframe_query::query_row(
    schema = "examples/db/schema.sql",
    owned,
    queries(by_id(id: i64) = file("examples/db/queries/account_by_id.sql")),
)]
pub struct OwnedAccount;

# async fn example(
#     mut conn: rowframe_query::rowframe::postgres::PooledPostgresConnection<tokio::net::TcpStream>,
# ) -> Result<(), Box<dyn std::error::Error>> {
let account: Option<OwnedAccount> = OwnedAccount::by_id(&mut conn, 42).await?;
# Ok(())
# }
```

Zero rows return `None`. If execution yields a second row, the optional
method returns `rowframe::Error::TooManyRows`.

## Scalar queries

Use `scalar` for queries that each project one column. The macro infers the
Rust value and its nullability from each query independently.

```no_run
#[rowframe_query::query_row(
    schema = "examples/db/schema.sql",
    scalar,
    queries(
        all_ids = "SELECT id FROM account ORDER BY id",
        by_id(id: i64) = "SELECT id FROM account WHERE id = $1",
        latest_id -> one = "SELECT MAX(id) AS latest_id FROM account",
    ),
)]
pub struct AccountIds;

# async fn example(
#     mut conn: rowframe_query::rowframe::postgres::PooledPostgresConnection<tokio::net::TcpStream>,
# ) -> Result<(), Box<dyn std::error::Error>> {
let response = AccountIds::all_ids(&mut conn).await?;
let ids = response.rows().collect::<Result<Vec<i64>, _>>()?;
let found: Option<i64> = AccountIds::by_id(&mut conn, 42).await?;
let latest: Option<i64> = AccountIds::latest_id(&mut conn).await?;
# Ok(())
# }
```

A proven upper bound of one row selects the optional result. Other queries
return a typed response whose `rows()` iterator decodes values in SQL order.
`-> many` selects the iterator, `-> optional` checks for zero or one row, and
`-> one` requires exactly one row. Both single-row modes return `TooManyRows`
if a second row arrives. The required mode returns `NoRows` if no row arrives.

The outer `Option` for an optional owned result represents row presence. A
nullable column adds an inner `Option`, so `Some(None)` represents a row with
SQL NULL. For a borrowed value, a single-row method retains the response in a
`SingleRow` and `.project()` yields the value. The `owned` flag selects owned
text, bytes, and JSON as it does for row queries.

```compile_fail
#[rowframe_query::query_row(
    scalar,
    schema = "examples/db/schema.sql",
    queries(invalid = "SELECT id, email FROM account"),
)]
struct InvalidScalar;
```

## JSON and Serde

Enable the `serde` feature on `rowframe_query` and pass the query response
to `serde_json::to_writer`.

```no_run
# #[rowframe_query::query_row(
#     schema = "examples/db/schema.sql",
#     queries(
#         all = "SELECT id, email FROM account ORDER BY id",
#         by_id(id: i64) = "SELECT id, email FROM account WHERE id = $1",
#     ),
# )]
# struct Account;
# #[cfg(feature = "serde")]
# async fn example(
#     mut conn: rowframe_query::rowframe::postgres::PooledPostgresConnection<tokio::net::TcpStream>,
# ) -> Result<(), Box<dyn std::error::Error>> {
# let mut writer = Vec::new();
let accounts = Account::all(&mut conn).await?;
serde_json::to_writer(&mut writer, &accounts)?;
# Ok(())
# }
```

A many-row response writes a JSON array in row order, including `[]` for an
empty response. It visits the buffered rows once and passes each decoded
projection to the serializer. Borrowed text, bytes, and JSON come directly
from the buffer. `serde_json::to_writer` embeds raw JSON fields as JSON values.
Formats accepting unknown-length sequences can serialize this response type.

The same call accepts the optional result from `Account::by_id`. A found
row writes one object and a missing row writes `null`. Generated serializers
use SQL output names as object keys by default, including aliases. SQL NULL
appears as `null` within an object by default. Decode errors become
serialization errors.

Set `omit_null`, `rename`, and `skip` on the struct to configure every query that
returns that projection.

```rust
#[rowframe_query::query_row(
    schema = "examples/db/schema.sql",
    omit_null = only(display_name, email),
    rename = all(camelCase, _type => "type"),
    queries(
        all = "SELECT id, display_name, email, account_type AS _type FROM account",
    ),
)]
pub struct Account;
```

- `omit_null = all` skips every nullable field whose value is `None`.
  `omit_null = only(display_name, email)` skips just the listed fields when
  they are `None`. A nonnullable field is always emitted. A missing optional
  row still serializes as `null`.
- `rename = all(camelCase)` applies a case convention to every key.
  `rename = only(_type => "type")` changes selected keys. Explicit mappings
  within `all(...)` take precedence over case conversion.
- `skip(internal_id)` omits a projected field from the serialized row. Rust
  callers can access the decoded field even when its type has no `Serialize`
  implementation.
- Case conventions use Serde's spellings. Supported styles are `lowercase`,
  `UPPERCASE`, `PascalCase`, `camelCase`, `snake_case`,
  `SCREAMING_SNAKE_CASE`, `"kebab-case"`, and `"SCREAMING-KEBAB-CASE"`.

Selectors refer to the generated Rust fields, including raw identifiers such
as `r#type`. The macro rejects unknown or repeated selectors and duplicate
serialized keys at compile time. These options configure serialization only.

## Batch input IDs with a slice

Enable `postgres-array` and declare a positional slice parameter to bind the
whole collection as one PostgreSQL array. The macro checks the element type
and encodes the borrowed slice using `PgArrayRef`. You can pass a subslice
without allocating a new vector or building a variable-length SQL string.

```rust
# #[cfg(feature = "postgres-array")]
# mod example {
use rowframe_query::{Error, QueryExecutor, query_row};

#[query_row(
    schema = "examples/db/schema.sql",
    queries(
        by_ids(ids: &[i64]) =
            "SELECT id, email FROM account WHERE id = ANY($1) ORDER BY id",
    )
)]
struct Account;

async fn lookup(db: &mut impl QueryExecutor, ids: &[i64]) -> Result<(), Error> {
    for group in ids.chunks(64) {
        let accounts = Account::by_ids(db, group).await?;
        for account in accounts.rows() {
            let account = account?;
            println!("{} {:?}", account.id, account.email);
        }
    }
    Ok(())
}
# }
```

Choose the group size for your data. Calling the generated method with an empty
slice binds an empty array. In this query duplicate IDs within a group match
the same account once, missing IDs yield no row, and `ORDER BY` sorts each
group independently. Each call uses a separate SQL statement. Use independent
pipelined lookups when you need one outcome per input. A positional `&[u8]`
remains a single `bytea` parameter.

## Reading in batches

Use `-> batches` on a row or scalar query to fetch a bounded number of rows
at a time. Pass the batch size as the last argument. PostgreSQL accepts sizes
from 1 through `i32::MAX`.

```no_run
use std::num::NonZeroU32;

#[rowframe_query::query_row(
    schema = "examples/db/schema.sql",
    queries(
        scan(first: i64) -> batches =
            "SELECT id, email FROM account WHERE id >= $1 ORDER BY id",
    ),
)]
pub struct Account;

# async fn example(
#     mut conn: rowframe_query::rowframe::postgres::PooledPostgresConnection<tokio::net::TcpStream>,
# ) -> Result<(), Box<dyn std::error::Error>> {
let mut reader = Account::scan(&mut conn, 42, NonZeroU32::new(128).unwrap()).await?;
while let Some(batch) = reader.next_batch().await? {
    for row in batch.rows() {
        println!("{:?}", row?.email);
    }
}
# Ok(())
# }
```

The method fetches the first batch. Each subsequent fetch reuses the receive
buffer, so finish with borrowed fields before requesting the next batch.
The reader holds the connection, including a pooled connection, until it is
released. Read through `None` or call `reader.close().await?` before stopping
early. Dropping a suspended reader closes the connection. Batch size limits
row count, and the buffer can grow to fit the largest batch in bytes.

```compile_fail
#[rowframe_query::query_row(
    schema = "examples/db/schema.sql",
    queries(invalid -> batches = "DELETE FROM account"),
)]
struct InvalidBatch;
```

## Connections

- `rowframe::postgres::AsyncPostgresConnection` returns a response borrowing
  the connection's receive buffer.
- `rowframe::postgres::PooledPostgresConnection` decodes owned single rows
  and owned single scalars in place. It transfers the buffer lease for a
  buffered iterator or borrowed single row, so the connection can run another
  query or return to Deadpool while the response is live. Empty results
  leave the receive buffer on the connection. Pass a Deadpool checkout as
  `&mut *checkout`.
- Enable `postgres-config` to parse a PostgreSQL URL into
  `rowframe_query::rowframe::postgres::PostgresConnectionOptions`.
- The `postgres-async-tls` and `postgres-deadpool` features enable the
  corresponding transports and pool integration in `rowframe`.

The default `postgres-buffer-pool` feature enables recycling of detached
receive buffers in `rowframe`. Disable default features to free detached
buffers when their responses drop. Generated queries and Deadpool still work
in that configuration. If your application also depends on `rowframe`
directly, disable its default features there as well. Cargo combines features
enabled by dependencies on the same crate.

Buffered queries and commands reuse prepared statements on their physical
connection. Batch readers use an unnamed portal. The caches are bounded and
`DISCARD ALL` clears the session's cached statements and types. Retire pooled
connections after committing a
migration on another session that replaces custom types or changes a query's
result shape. Keep generated relation and type names schema-qualified when
the application changes its search path.

### Custom executors

Implementations of [`QueryExecutor`] provide a borrowed `Buffer<'conn>`
and a retained `Response<'conn>`. Implement `query_buffer` to return the
former and `retain` to transfer it into the latter. Direct connections can
use the same type for both. The executor also provides `Stream`, `start_batches`,
`type_oids` and `execute_command`. Generated queries pass native PostgreSQL
`ToSql` parameters to these methods. Applications using the supplied
connections or transactions already have these implementations.

## Derive a decoder without SQL files

For dynamic SQL, [`FromRow`](derive@FromRow) reads fields in declaration order and
checks the row width. The lifetime allows text to borrow the result.

```rust
use rowframe_query::{Error, FromRow, RowSource};

#[derive(FromRow)]
struct Account<'row> {
    id: i64,
    email: Option<&'row str>,
}

fn print_accounts(source: impl RowSource) -> Result<(), Error> {
    let accounts = source.into_typed::<Account<'static>>();
    for account in accounts.rows() {
        let account = account?;
        println!("{} {:?}", account.id, account.email);
    }
    Ok(())
}
```

## Tests

From the `rowframe_query` directory, run `cargo test --all-features` for the
offline suite. For the live PostgreSQL integration tests below, set
`ROWFRAME_QUERY_TEST_PG_ADDR` to the address of a disposable PostgreSQL server
with a `rowframe_query` database and user. The tests read
`ROWFRAME_QUERY_TEST_PG_PASSWORD` when it is set.

```sh
cargo test --test queries postgres_generated_queries -- --ignored
cargo test --test named_queries postgres_named_struct_parameters -- --ignored
cargo test --features serde --test serde postgres_serializes -- --ignored
cargo test --all-features --test codec -- --ignored
```

Run `tests/run-postgis.sh` with Docker and OpenSSL to test against a
disposable PostGIS instance. In a workspace checkout, add `--workspace`
to include the driver and schema adapter tests. Set
`ROWFRAME_QUERY_POSTGIS_IMAGE` to select an image with PostGIS, Raster and
Topology available.

## PostgreSQL benchmarks

The [benchmark guide](https://github.com/h-i-v-e/rowframe/tree/main/rowframe_query/benchmarks/postgres)
explains how to compare Rowframe, SQLx and tokio-postgres with the same SQL,
data and checksums. The benchmark runs in a separate Cargo workspace.

## License

This crate is licensed under [Zero-Clause BSD (0BSD)](https://opensource.org/license/0bsd).
The full text is in `LICENSE`.
