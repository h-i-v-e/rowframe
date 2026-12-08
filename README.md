# rowframe-query

Generate Rust row types and async PostgreSQL methods from SQL and a
`schema_conform` schema. Queries proven to return at most one row have an
optional result. Many-row queries return a `rowframe::TypedResponse` and decode
rows as you iterate. By default, text and byte fields borrow the response.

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

Use `concat!` to assemble a statement from string literals and `file(...)`
fragments. For example, if `db/queries/account_projection.sql` contains
`SELECT id, email FROM account`, write:

```ignore
#[query_row(queries(
    by_id(id: i64) = concat!(
        file("db/queries/account_projection.sql"),
        " WHERE id = $1",
    ),
))]
pub struct Account;
```

The parts are joined verbatim. Include any spaces or newlines your SQL needs.
Nested `concat!` calls work too. Each file is tracked relative to the declaring
crate's manifest directory. The PostgreSQL schema checks and result inference
use the assembled SQL. `sqlite_queries(...)` accepts the same composition syntax.

Declare shared SQL constants in `fragments(...)` and use their names in
several queries:

```ignore
#[query_row(
    fragments(ACCOUNT_SELECT = "SELECT id, email FROM account"),
    queries(
        by_id(id: i64) = concat!(ACCOUNT_SELECT, " WHERE id = $1"),
        by_email(email: &str) = concat!(ACCOUNT_SELECT, " WHERE email = $1"),
    ),
)]
pub struct Account;
```

Fragment names are scoped to the `query_row` declaration. They can also be
used in `sqlite_queries(...)` or as the entire query. A fragment can be a
literal, a `file(...)`, or a `concat!` expression using other fragments.

Declare Rust parameters in PostgreSQL placeholder order. Repeated uses of a
placeholder bind the same argument. Query output names become fields. Give
computed columns and ambiguous output names explicit aliases. Each query on
the struct must return the same names and compatible types in the same order.
A field becomes `Option<T>` if any query can return NULL for it, including
when analysis leaves nullability unknown.

The built-in result mappings cover PostgreSQL integers, floats, booleans,
text and character types, `bytea`, and UUIDs (as `u128`). Query arguments
support the primitive codecs understood by `rowframe`, including `Option<T>`.
Optional features and explicit type mappings extend this list.

Use `schema = "migrations/schema.sql"` to override the default schema path.
Relative paths resolve against the declaring crate's manifest directory. Cargo
tracks the schema and query files.
The checked SQL and schema are read at compile time. The database used for
execution should match the declared schema.

Alternatively, use `catalog = "db/query-catalog.json"` to check queries
against a file written by `schema_conform::postgres::export_query_catalog`.
Generate the file from a PostgreSQL database after applying its migrations.
Compilation reads the catalog file offline.

This example generates `Account<'row>` with `id: i64` and
`email: Option<&'row str>`. The re-exported `#[derive(rowframe_query::FromRow)]`
also works on manually declared structs decoded by field order.

With `sqlite-async`, use `#[derive(rowframe_query::FromNamedRow)]` for SQLite
queries whose result columns are chosen at runtime. The derive matches fields
to column names in any order and permits extra columns. A manual projection can
borrow text and bytes from the `SqliteRow`.

```ignore
#[derive(rowframe_query::FromNamedRow)]
struct AccountName<'row> {
    id: i64,
    #[rowframe(rename = "display_name")]
    name: &'row str,
}
```

Use `#[rowframe(flatten)]` to decode a nested struct from the same row and
`#[rowframe(skip)]` to initialize a field with `Default`.
Enable `json` and `serde` to deserialize a SQLite `TEXT` column with
`#[rowframe(json)]`. An `Option<T>` field decodes JSON `null` as `None`.
The attribute requires a non-NULL SQLite value.

## Commands and transactions

`INSERT`, `UPDATE`, and `DELETE` without `RETURNING` generate methods that
return `ExecuteResult`. Commands can share a declaration with row queries.
The row queries determine the fields on the generated struct.

```ignore
#[rowframe_query::query_row(
    queries(
        by_id(id: i64) = "SELECT id, email FROM account WHERE id = $1",
        set_email(id: i64, email: &str) = "UPDATE account SET email = $2 WHERE id = $1",
    ),
)]
pub struct Account;

let mut tx = conn.begin().await?;
let updated = Account::set_email(&mut tx, 42, "ada@example.test")
    .await?
    .rows_affected();
tx.commit().await?;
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
| `uuid` | `uuid::Uuid` with an explicit `types("uuid" => Uuid)` mapping |
| `chrono` | `NaiveDate`, `NaiveTime`, `NaiveDateTime`, and `DateTime<Utc>` |
| `decimal` | `rust_decimal::Decimal` for PostgreSQL `numeric` |
| `json` | `serde_json::Value` for `json` and `jsonb`, with optional raw JSON mappings |
| `postgres-array` | `rowframe::postgres::PgArray<T>` for binary arrays of supported built-in and mapped element types |
| `postgres-interval` | `rowframe::postgres::PgInterval` for binary `INTERVAL` values with independent months, days, and microseconds |
| `postgres-postgis` | `rowframe::postgres::GeographyPoint` for `geography(Point, 4326)` |

An inferred array projection uses `PgArray<Option<T>>` because each element
can be SQL NULL. Bind either `PgArray<T>` or `PgArray<Option<T>>`. Array
dimensions and lower bounds remain available through the Rust value.
Use `types("json" => &JsonRawValue)` with `rowframe::codec::JsonRawValue` to
borrow JSON directly from the result.

Register an application type in `types(...)` to use it for query inputs and
outputs. Include its PostgreSQL declaration in the schema when the application
owns the type. The Rust type implements `FromSql` for reads and `ToSql` for
bindings. With the `serde` feature, a custom projected field also implements
`serde::Serialize`.

```ignore
#[rowframe_query::query_row(
    types("app.booking_state" => BookingState),
    queries(
        by_state(filter: &BookingFilter) =
            "SELECT id, state FROM app.booking WHERE state = :state",
    ),
)]
pub struct Booking;
```

The macro checks the SQL type against the schema, and Rust checks that the
argument field uses the mapped codec. The executor resolves a custom PostgreSQL
type by schema and name and caches its scalar and array OIDs on the physical
connection. Lookups in an open transaction use its current catalog because
transaction-local types can disappear on rollback.
For custom arrays, map the element type, such as `types("public.role_type" => Role)`.
For a PostGIS point, use `types("public.geography" => GeographyPoint)` with the
schema where PostGIS is installed. A nullable column projects as `Option<GeographyPoint>`.
Queries that bind PostgreSQL-specific codecs use a PostgreSQL executor.
An explicit SQLite override can use a codec whose Rust type also implements
`rowframe::sqlite::ToSql`, such as `Uuid` with the `uuid` feature. SQLite binds
UUIDs as 16-byte blobs.
Custom decoders used with the manual `FromRow` derive implement `FromSql`.

## Named parameters from a struct

Pass a single struct argument to a query that uses `:field` placeholders.
Each name matches a Rust field and can appear more than once. Fields can be
declared in any order and the same struct can supply different queries.

```ignore
pub struct AccountFilter<'a> {
    pub id: i64,
    pub email: &'a str,
}

#[rowframe_query::query_row(
    queries(by_email(filter: &AccountFilter<'_>) = "
        SELECT id, email FROM account
        WHERE id = :id AND email = :email
    "),
)]
pub struct Account;

// In an async function:
let filter = AccountFilter { id: 42, email: "ada@example.test" };
let result = Account::by_email(&mut conn, &filter).await?;
```

The macro infers PostgreSQL bind types from the SQL and schema at compile
time. Rust checks the corresponding field types. Use a cast such as
`CAST(:email AS text)` when
a placeholder has no type context. An `Option<T>` field binds SQL NULL
when it is `None`. Values are bound separately from the statement, and any
fields borrowed by the output come from the result buffer.

Named parameters also work in `file("...")` queries. Each query uses
either named fields or positional arguments. An SQLite override reuses the
same named fields and can reference them in a different order. In a
PostgreSQL array subscript, parenthesize a named expression as in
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

```ignore
if let Some(row) = Account::by_id(&mut conn, 42).await? {
    let account = row.project()?;
    println!("{} {:?}", account.id, account.email);
}

let accounts = Account::all(&mut conn).await?;
for account in accounts.rows() {
    let account = account?;
    println!("{} {:?}", account.id, account.email);
}
```

The optional response holds the buffer for a borrowed row. A struct with only
owned fields returns `Result<Option<Self>, rowframe::Error>` directly. Use the
`owned` flag on `#[query_row]` to generate `String` and `Vec<u8>` fields for
text and bytes, so the result can outlive the response buffer.

```ignore
#[rowframe_query::query_row(
    owned,
    queries(by_id(id: i64) = file("db/queries/account_by_id.sql")),
)]
pub struct OwnedAccount;

// In an async function:
let account: Option<OwnedAccount> = OwnedAccount::by_id(&mut conn, 42).await?;
```

Zero rows return `None`. If execution yields a second row, the optional
method returns `rowframe::Error::TooManyRows`, including for SQLite overrides.

## JSON and Serde

Enable the `serde` feature on `rowframe-query` and pass the query response
to `serde_json::to_writer`.

```ignore
let accounts = Account::all(&mut conn).await?;
serde_json::to_writer(&mut writer, &accounts)?;
```

A many-row response writes a JSON array in row order, including `[]` for an
empty response. It visits the buffered rows once and passes each decoded
projection to the serializer. Borrowed text and bytes come directly from
the buffer. Formats accepting unknown-length sequences can serialize
this response type.

The same call accepts the optional result from `Account::by_id`. A found
row writes one object and a missing row writes `null`. Generated serializers
use SQL output names as object keys by default, including aliases. SQL NULL
appears as `null` within an object by default. Decode errors become
serialization errors.

Set `omit_null` and `rename` on the struct to configure every query that
returns that projection.

```ignore
#[rowframe_query::query_row(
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
- Case conventions use Serde's spellings. Supported styles are `lowercase`,
  `UPPERCASE`, `PascalCase`, `camelCase`, `snake_case`,
  `SCREAMING_SNAKE_CASE`, `"kebab-case"`, and `"SCREAMING-KEBAB-CASE"`.

Selectors refer to the generated Rust fields, including raw identifiers such
as `r#type`. The macro rejects unknown or repeated selectors and duplicate
serialized keys at compile time. These options configure serialization only.

## Connections

- `rowframe::postgres::AsyncPostgresConnection` returns a response borrowing
  the connection's receive buffer.
- `rowframe::postgres::PooledPostgresConnection` transfers its buffer lease to
  the response. The connection can run another query or return to Deadpool
  while the response is live. Pass a Deadpool checkout as `&mut *checkout`.
- The `postgres-async-tls` and `postgres-deadpool` features enable the
  corresponding transports and pool integration in `rowframe`.

The default `postgres-buffer-pool` feature enables recycling of detached
receive buffers in `rowframe`. Disable default features to free detached
buffers when their responses drop. Generated queries and Deadpool still work
in that configuration. If your application also depends on `rowframe`
directly, disable its default features as well and select the backends you
need. Cargo combines features enabled by dependencies on the same crate.

Generated PostgreSQL queries reuse prepared statements on their physical
connection. The caches are bounded and `DISCARD ALL` clears the session's
cached statements and types. Retire pooled connections after committing a
migration on another session that replaces custom types or changes a query's
result shape. Keep generated relation and type names schema-qualified when
the application changes its search path.

## SQLite execution

Enable `sqlite-async` to call the generated methods with
`rowframe::sqlite::AsyncSqliteConnection` or an `AsyncSqliteTransaction`.
The worker executes the query and returns an owned response. The generated
projection borrows its text and byte fields from that response.

For synchronous tests, enable `sqlite` (also enabled by `sqlite-test`) and pass an in-memory
`rowframe::sqlite::SqliteConnection` to the same generated methods. Run it on a
current-thread test runtime. The SQLite adapter executes the synchronous query
inline, then the normal positional decoder reads the results.

With SQLite support disabled, the macro skips `sqlite_queries(...)`
and its SQL files. Use `sqlite_queries` to provide dialect-specific SQL.
Override projections must match the analyzed column order and use compatible
SQLite storage classes.

```ignore
#[rowframe_query::query_row(
    queries(by_id(id: i64) = file("db/queries/account_by_id.sql")),
    sqlite_queries(by_id = "SELECT id, email FROM account WHERE id = ?1"),
)]
pub struct Account;
```

An override can also use `file("...")`. Use SQLite `?N` placeholders in
positional overrides or keep the PostgreSQL `$N` placeholders. The macro
rewrites `$N` to `?N` in shared SQL and positional overrides.
For named parameters, the macro generates SQLite `?N` placeholders for shared
SQL and overrides. SQLite's native integer and real encodings use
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
cargo test --test named_queries postgres_named_struct_parameters -- --ignored
cargo test --features serde --test serde postgres_serializes -- --ignored
cargo test --all-features --test codec -- --ignored
```
