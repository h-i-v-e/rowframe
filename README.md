# schema_conform

Apply a desired SQL schema to an existing database. Choose the target adapter and pass an idle synchronous connection. The adapter reads the live catalog and applies changes. A second run against a matching database applies zero statements. PostgreSQL and SQLite apply changes in a transaction. MariaDB commits DDL statement by statement.

| Target | Schema file dialects through the shared schema API |
| --- | --- |
| PostgreSQL | PostgreSQL, SQLite, MariaDB |
| SQLite | PostgreSQL, SQLite, MariaDB |
| MariaDB | PostgreSQL, SQLite, MariaDB |

### Cargo features

The `postgres`, `sqlite`, and `mariadb` features are enabled by default. Turn off default features to build with only the adapters you use.

```toml
schema_conform = { path = "../schema_conform", default-features = false, features = ["sqlite"] }
```

Each database feature enables its migration adapter and driver. PostgreSQL DDL parsing is available in every build as a common schema input. Native SQLite and MariaDB input require their corresponding features. Requesting a disabled adapter through `Schema` returns `FeatureDisabled`.

Enable `query-analysis` alongside `postgres` or `sqlite` to expose that dialect's query analyzer. For SQLite with analysis, set `default-features = false` and `features = ["sqlite", "query-analysis"]`.

### Reuse one schema across targets

Parse a schema once with `Schema::parse`. `validate_for` checks each requested target's representation before you apply any changes. Each adapter's `migrate_schema` uses the same parsed schema and checks its live catalog, session, and existing data when applying changes.

```rust,no_run
# #[cfg(all(feature = "postgres", feature = "sqlite", feature = "mariadb"))]
# {
use rusqlite::Connection;
use schema_conform::{
    Dialect, MigrationOptions, Schema, SqliteDateStorage, SqliteOptions,
    SqliteTimestampStorage, Target, sqlite,
};

let schema = Schema::parse(
    "CREATE TABLE event (id bigint PRIMARY KEY, day date DEFAULT CURRENT_DATE,
                         created_at timestamptz NOT NULL DEFAULT CURRENT_TIMESTAMP)",
    Dialect::Postgres,
)?;
let options = MigrationOptions {
    sqlite: SqliteOptions {
        date: SqliteDateStorage::UnixDays,
        timestamp_with_time_zone: SqliteTimestampStorage::UnixMilliseconds,
        ..SqliteOptions::default()
    },
    ..MigrationOptions::default()
};
schema.validate_for(
    &[Target::Postgres, Target::Sqlite, Target::MariaDb { database: "app" }],
    &options,
)?;
let mut db = Connection::open("app.db")?;
sqlite::migrate_schema(&mut db, &schema, &options)?;
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

`Schema::tables` exposes typed column types and defaults, keys, and indexes for schemas in the shared model. Each route translates a supported subset of the source dialect. An engine-specific definition can still work on its native engine and report a portability error for other targets. For example, SQLite `STRICT` tables and expression indexes are retained for SQLite. Native MariaDB database names bind to the selected database when you apply a parsed schema. An explicit database declaration still marks that target database as managed, so check the selected database when `allow_drops` is enabled. The existing `migrate` functions retain their dialect-specific entry points.

### Migration options

The defaults preserve the adapters' existing storage choices. SQLite storage options apply when translating from another dialect. Native SQLite SQL specifies its own storage.

| SQLite option | Choices |
| --- | --- |
| `date` | ISO 8601 text, integer days since 1970-01-01, Julian day `REAL` |
| `time` | ISO 8601 text, integer seconds or milliseconds since midnight. Times with an offset use text. |
| `timestamp`, `timestamp_with_time_zone` | ISO 8601-compatible text, Unix seconds or milliseconds, Julian day `REAL` |
| `arrays` | Reject, or store text with a check that the value is a JSON array |
| `json` | Plain text, validated JSON text, or reject |
| `decimal` | SQLite numeric affinity, exact digits as text, or reject |
| `boolean`, `sized_text` | Use affinity alone or enforce 0/1 and declared character limits |
| `uuid` | Text or a 16-byte `BLOB` |

SQLite uses UTC for translated current date and time defaults. Numeric timestamps without a time zone are interpreted against a UTC epoch. Integer seconds and milliseconds choose the corresponding default precision. Applications manage array element types, bounds, and queries, as well as arithmetic and ordering for decimal text. SQLite rejects an encoding change on an existing column containing non-NULL values, including a change between two integer units. Use a separate data migration to recode those values. [SQLite date and time functions](https://www.sqlite.org/lang_datefunc.html)

Both SQLite and MariaDB let you reject generated-only identity and nullable index ordering differences. MariaDB also lets you opt into a bounded decimal for unbounded `NUMERIC` and decline conversion of `TIMESTAMPTZ` to MariaDB `TIMESTAMP`. Type-specific choices apply to translated DDL. `allow_drops` applies to every adapter.

### Infer SQL result columns

Pass a parsed `Schema` and a PostgreSQL or SQLite statement to the corresponding `infer_columns` function. It returns `Vec<ResultColumn>` in projection order, including duplicate names and wildcard expansions. A direct reference inherits its column name. A computed output expression requires an explicit alias. Column alias lists on CTEs or PostgreSQL derived tables can also name projected expressions. Analysis uses the schema and the SQL text without executing the supplied statement.

```rust
# #[cfg(all(feature = "query-analysis", feature = "postgres", feature = "sqlite"))]
# {
use schema_conform::schema::{ColumnType, IntegerWidth};
use schema_conform::{Dialect, Schema, SqliteOptions, postgres, sqlite};

let schema = Schema::parse(
    "CREATE TABLE account (id bigint PRIMARY KEY, email text)",
    Dialect::Postgres,
)?;
let sql = "SELECT a.email AS contact, a.id FROM account AS a";
let columns = postgres::infer_columns(&schema, sql)?;
assert_eq!(columns[0].name, "contact");
assert_eq!(columns[0].column_type, ColumnType::Text);
assert_eq!(columns[1].column_type, ColumnType::Integer(IntegerWidth::Big));

let sqlite_columns = sqlite::infer_columns(&schema, sql, &SqliteOptions::default())?;
assert_eq!(sqlite_columns, columns);
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

The analyzer binds names within joins, nested queries and CTEs, resolves compound query output by position, and supports `INSERT`, `UPDATE`, and `DELETE` projections with `RETURNING`. Type inference covers literals, casts, operators, conditional expressions, common window and aggregate functions, and built-in signatures. It reports unsupported SQL, unknown or ambiguous references, missing output aliases, and unresolved result types as `QueryTypeError`. Use `infer_columns_with_options` for placeholder type hints. PostgreSQL also accepts a schema search path and additional scalar function signatures.

PostgreSQL built-in metadata comes from the PostgreSQL 18 bootstrap catalog. SQLite built-ins follow the bundled SQLite version. The supported subset uses schema tables, derived queries, and CTEs as `FROM` sources. Table-valued functions, mutually recursive CTEs, and expression wildcards produce unsupported-construct errors.

Use the same `SqliteOptions` as the migration when analyzing a translated SQLite schema. Direct SQLite references report types from the declaration or selected storage representation. SQLite values can vary by row in ordinary tables. When an expression can return different storage classes, or its result type depends on an untyped column, `infer_columns` returns a type error. Use an explicit cast to choose a representation. [SQLite typing rules](https://www.sqlite.org/datatype3.html)

### PostgreSQL target

```rust,no_run
# #[cfg(feature = "postgres")]
# {
use postgres::{Client, NoTls};
use schema_conform::postgres::migrate;

let mut client = Client::connect("host=localhost user=app dbname=app", NoTls)?;
let schema_sql = r#"
    CREATE TABLE public.account (
        id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
        email text NOT NULL UNIQUE
    );
"#;
let report = migrate(&mut client, schema_sql, false)?;
println!("Applied {} statements", report.applied_statements);
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

### Supported PostgreSQL definitions

- Ordinary tables and built-in column types, including sized text, numeric types, arrays, serial, and standard identity columns.
- Nullability, simple literal defaults, `CURRENT_DATE` on dates, current clock defaults on times, and `CURRENT_TIMESTAMP` on timestamp columns.
- Primary keys, unique constraints, and foreign keys with explicit referenced columns.
- Named indexes over columns using the default B-tree operator classes and collations.
- Column type changes that PostgreSQL can apply without a custom conversion expression.

The desired SQL uses `CREATE TABLE`, `CREATE INDEX`, and optional `CREATE SCHEMA` declarations. Native PostgreSQL schemas also accept `CREATE FUNCTION`, `CREATE PROCEDURE`, and `CREATE TRIGGER` on tables. Unqualified object names resolve to `public`. Use schema-qualified names for other namespaces. Developers handle data backfills, renames, and custom type conversions separately.

PostgreSQL matches each routine by schema, name, and input argument types and matches each trigger by table and name. A compatible routine change uses `CREATE OR REPLACE`. If PostgreSQL requires recreation, the migration drops the routine with `RESTRICT` and restores its owner, grants, and comment. Other dependencies can block the drop and roll back the transaction. Declare routines in dependency order. The adapter applies trigger definitions after routines, and restores a trigger's enabled state and comment when replacing it.

Migration calls on the same database serialize using a transaction-scoped advisory lock. Coordinate external schema changes with migration runs, especially operations that replace or rename entire schemas.

### SQLite target

Pass `SourceDialect::Postgres` to translate a PostgreSQL table schema. Pass `SourceDialect::Sqlite` for native `CREATE TABLE`, `CREATE [UNIQUE] INDEX`, and `CREATE TRIGGER` statements. A native trigger declaration needs its target table in the desired schema. SQLite supports application-registered SQL functions and has no SQL stored-procedure DDL. Native schema expressions can use functions and collations supplied by the bundled SQLite library.

```rust,no_run
# #[cfg(feature = "sqlite")]
# {
use rusqlite::Connection;
use schema_conform::sqlite::{SourceDialect, migrate};

let schema_sql = r#"
    CREATE TABLE public.account (
        id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
        email text NOT NULL UNIQUE,
        active boolean NOT NULL DEFAULT true,
        created_at timestamptz NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
"#;
let mut connection = Connection::open("app.db")?;
let report = migrate(&mut connection, schema_sql, SourceDialect::Postgres, false)?;
println!("Applied {} statements", report.applied_statements);
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

Unqualified names and the PostgreSQL `public` and `main` namespaces map to SQLite `main`. Other PostgreSQL namespaces and names that collide in SQLite produce errors. The conversion carries over supported nullability, defaults, primary keys, unique constraints, foreign keys and their actions, and column indexes.

| PostgreSQL types | SQLite column types |
| --- | --- |
| Integer, boolean | `INTEGER` (`INT` for ordinary single-column integer primary keys) |
| Serial or identity on a single-column integer primary key | `INTEGER PRIMARY KEY AUTOINCREMENT` |
| Real, double precision | `REAL` |
| Numeric | `NUMERIC` |
| Character, text, UUID, JSON, date, time, timestamp | `TEXT` |
| Bytea | `BLOB` |

Translated columns follow SQLite type affinity, including its numeric precision rules. With default options, PostgreSQL length limits, time zone handling, identity insertion rules, and index NULL ordering take on SQLite behavior. Arrays require the opt-in JSON representation. Types without mappings produce errors. Serial or identity columns require a single-column integer primary key. [SQLite type affinity](https://sqlite.org/datatype3.html)

SQLite rebuilds a table when needed and copies existing rows by column name. It reinstalls persistent triggers after copying rows and replaces changed trigger definitions inside the same transaction. Changes that fail a constraint roll back, including violations in affected foreign keys. An unqualified temporary trigger can block a rebuild when its target shares a name with a table in `main`. The migration preserves the caller's foreign key enforcement setting. Enable `PRAGMA foreign_keys = ON` on application connections to enforce constraints during regular writes.

### MariaDB target

Use MariaDB 10.11 or newer and select an existing database when opening the connection. Pass `SourceDialect::Postgres` to translate a PostgreSQL table schema or `SourceDialect::MariaDb` for native MariaDB DDL. The adapter supports ordinary InnoDB tables, common types and literal defaults, primary and unique keys, foreign keys, and column indexes. Native declarations may also include stored functions, procedures, and triggers. Write compound bodies with their internal semicolons and terminate the entire declaration with a semicolon. Omit the MariaDB client's `DELIMITER` directives.

```rust,no_run
# #[cfg(feature = "mariadb")]
# {
use mysql::Conn;
use schema_conform::mariadb::{SourceDialect, migrate};

let schema_sql = r#"
    CREATE TABLE public.account (
        id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
        email text NOT NULL UNIQUE,
        active boolean NOT NULL DEFAULT true,
        created_at timestamptz NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
"#;
let mut connection = Conn::new("mysql://app:password@localhost:3306/app")?;
let report = migrate(&mut connection, schema_sql, SourceDialect::Postgres, false)?;
println!("Applied {} statements", report.applied_statements);
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

Unqualified PostgreSQL names and `public` map to the selected database. Use the selected database name to qualify native MariaDB names when calling the dialect-specific `migrate`. `CREATE TABLE` and `CREATE [UNIQUE] INDEX` declare the desired structure. PostgreSQL serial and identity map to `AUTO_INCREMENT` on a single integer primary key. MariaDB permits explicit values in these columns. Text comparisons and timestamp ranges follow the target database. PostgreSQL arrays and unsupported server-specific options produce errors. PostgreSQL `numeric` without a precision requires an explicit bounded decimal option. Give a foreign key a new constraint name when changing its actions so MariaDB can replace it in a single statement.

MariaDB uses `CREATE OR REPLACE` for changed programs, keeps the live definer when the declaration omits one, and keeps an existing trigger's position within its event group unless the desired declaration specifies `FOLLOWS` or `PRECEDES`. Declare trigger order dependencies before the triggers that reference them. MariaDB applies these changes under its existing per-statement DDL and partial-migration semantics.

### Scope of routine and trigger declarations

Use the same engine for the source and target whenever the schema declares routines or triggers. Each declaration manages its matching object. Changing a declared definition can require replacement even with `allow_drops` disabled. For routines, an input signature change declares a different overload in PostgreSQL. Dropping a table can remove its attached triggers.

Desired `FLOAT` defaults must round-trip through MariaDB's catalog representation. For existing defaults with more precision, comparison uses the rounded catalog value.

A named lock serializes migrations using this adapter. Coordinate external DDL separately. The connection must use autocommit with foreign key, unique, and check constraint enforcement enabled, and `explicit_defaults_for_timestamp` enabled. MariaDB DDL implicitly commits. If a later statement fails, `Error::MariaDbPartialMigration` reports the count of earlier statements acknowledged by the server. You can correct the failure and rerun to reconcile the current schema. [MariaDB implicit commits](https://mariadb.com/docs/server/reference/sql-statements/transactions/sql-statements-that-cause-an-implicit-commit)

### Drops

Passing `false` skips omitted tables and columns and reports them in `MigrationReport::skipped_drops`. Passing `true` removes omitted columns from declared tables. For PostgreSQL input, an explicit `CREATE SCHEMA` declaration also makes the corresponding target namespace eligible for table removal. On SQLite, `CREATE SCHEMA public` or `CREATE SCHEMA main` manages all ordinary tables in `main`. For MariaDB, `CREATE SCHEMA public` in PostgreSQL input or a `CREATE DATABASE` or `CREATE SCHEMA` declaration for the selected database in native input marks that database as managed. An explicit schema declaration is appropriate for a dedicated namespace whose tables are all listed in the desired definition. SQLite input manages only the declared tables.

Constraints and indexes belonging to declared tables are reconciled in either mode. Columns are identified by name. Editing a column name with drops enabled removes the old column and creates a new one.

### Tests

`cargo test` runs unit tests and the in-memory SQLite integration suite. Run `cargo test --features query-analysis` to include the offline query inference suite. To run the PostgreSQL migrations and query metadata comparisons, point `SCHEMA_CONFORM_TEST_DATABASE_URL` at a disposable PostgreSQL 15 or newer database and run `cargo test --features query-analysis --test postgres_migration --test query_inference -- --ignored`. To run the MariaDB integration suite, set `SCHEMA_CONFORM_TEST_MARIADB_URL` to a disposable MariaDB server with credentials that can create and drop test databases, then run `cargo test --test mariadb_migration -- --ignored`.
