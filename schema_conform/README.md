# schema_conform

Apply a desired SQL schema to an existing database. Choose the target adapter and pass an idle synchronous connection. The adapter reads the live catalog and applies changes. A second run against a matching database applies zero statements. PostgreSQL and SQLite apply changes in a transaction. MariaDB commits DDL statement by statement.

| Target | Schema file dialects through the shared schema API |
| --- | --- |
| PostgreSQL | PostgreSQL, SQLite, MariaDB |
| SQLite | PostgreSQL, SQLite, MariaDB |
| MariaDB | PostgreSQL, SQLite, MariaDB |

## Choose an entry point

| Goal | Start here | Feature |
| --- | --- | --- |
| Inspect a PostgreSQL declaration without a connection | [`Schema::parse`] and [`Schema::tables`] | Always available |
| Check portability before connecting | [`Schema::validate_for`] and [`MigrationOptions`] | Each requested target |
| Preview DDL and dependent drops | `postgres::plan_schema` | `postgres` |
| Apply a parsed schema | `postgres::migrate_schema`, `sqlite::migrate_schema`, or `mariadb::migrate_schema` | Corresponding adapter |
| Infer PostgreSQL parameters, result types, and row bounds | `postgres::describe_query` | `postgres-offline` or `postgres` with `query-analysis` |
| Check SQLite projections | `sqlite::infer_columns` | `sqlite` with `query-analysis` |

A declaration describes the desired end state. Start by checking how the parser
resolved the table and its columns. This example runs without a database.

```rust
use schema_conform::{Dialect, Schema, schema::QualifiedName};

let schema = Schema::parse(
    "CREATE TABLE account (id bigint PRIMARY KEY, email text)",
    Dialect::Postgres,
)?;
let account = QualifiedName { schema: "public".into(), name: "account".into() };
let columns = &schema.tables()?[&account].columns;
assert_eq!(columns[0].name, "id");
assert!(!columns[0].nullable);
assert!(columns[1].nullable);
# Ok::<(), schema_conform::Error>(())
```

For a live migration, start with [`MigrationOptions::default`]. Inspect
[`MigrationReport::skipped_drops`] before opting in to removing omitted columns
or tables. Constraints and indexes can still be replaced with drops disabled.

### Cargo features

The `postgres`, `sqlite`, and `mariadb` features are enabled by default. Turn off default features to build with only the adapters you use.

```toml
schema_conform = { version = "0.1", default-features = false, features = ["sqlite"] }
```

Each database feature enables its migration adapter and driver. PostgreSQL DDL parsing is available in every build as a common schema input. Native SQLite and MariaDB input require their corresponding features. Requesting a disabled adapter through `Schema` returns `FeatureDisabled`.

Enable `query-analysis` alongside `postgres` or `sqlite` to expose that dialect's query analyzer. For SQLite with analysis, set `default-features = false` and `features = ["sqlite", "query-analysis"]`.

With default features disabled, `postgres-offline` provides PostgreSQL schema parsing, query analysis, and catalog snapshot import without database drivers. It enables `query-analysis` automatically.

Enable `postgres-catalog` to export PostgreSQL query catalog snapshots from a live database. This feature enables both `postgres` and `postgres-offline`.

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

PostgreSQL built-in metadata comes from the [PostgreSQL 18.0 bootstrap catalog](#regenerate-postgresql-built-ins). SQLite built-ins follow the bundled SQLite version. Both analyzers bind schema tables, derived queries, and CTEs as `FROM` sources. Mutually recursive CTEs and expression wildcards produce unsupported-construct errors.

PostgreSQL also binds functions in `FROM`, including correlated calls, `WITH ORDINALITY`, and `ROWS FROM`. The analyzer uses the selected overload to determine the result shape. A function can return one scalar column, declared output columns, or the fields of a named composite type. An anonymous `record` result needs a typed column list at the call site. The analyzer checks `COLLATE` syntax and built-in type compatibility without looking up collation names on a server. Use a catalog snapshot to expand system row types such as `pg_catalog.pg_class`, whose fields depend on the server version.

```sql
SELECT entry.value, entry.position
FROM unnest($1::bigint[]) WITH ORDINALITY AS entry(value, position)
```

Function output columns are conservatively nullable. The ordinal is non-null for rows emitted by the function. Outer joins can introduce nulls, and `ROWS FROM` and multi-array `unnest` can pad shorter results with nulls. Function sources do not imply a single-row bound.

Use the same `SqliteOptions` as the migration when analyzing a translated SQLite schema. Direct SQLite references report types from the declaration or selected storage representation. SQLite values can vary by row in ordinary tables. When an expression can return different storage classes, or its result type depends on an untyped column, `infer_columns` returns a type error. Use an explicit cast to choose a representation. [SQLite typing rules](https://www.sqlite.org/datatype3.html)

### Regenerate PostgreSQL built-ins

Cargo builds use checked-in Rust tables. They need no running database, PostgreSQL source checkout, or generator. The analyzer looks up overloaded functions and operators by name and borrows their argument types directly. The built-in version stays fixed when you change database servers.

To regenerate, use Perl and a clean PostgreSQL source tree at `REL_18_0`. The generator verifies the source digest before loading PostgreSQL's `Catalog.pm`. It reads the bootstrap types, routines, aggregates, operators, casts, and ranges, then applies argument names and defaults from `system_functions.sql`. Routines with `internal` or `cstring` inputs are excluded.

```sh
perl tools/generate-postgres-catalog.pl /path/to/postgresql-18.0
perl tools/generate-postgres-catalog.pl --check /path/to/postgresql-18.0
cargo test --locked --no-default-features --features postgres-offline
```

`--check` fails if the generated Rust or PostgreSQL license differs. For an upgrade, verify the new upstream release, review changes to the catalog formats and SQL definitions, update the pinned tag and digest in the generator, and review the regenerated diff.

### Analyze queries against a PostgreSQL catalog snapshot

Export metadata from an idle connection to a database with your migrations applied. Supply the exact names of the namespaces your queries use. The exporter reads the catalog in a read-only, repeatable-read transaction and produces deterministic, versioned JSON. Once saved, that JSON supplies the analyzer offline.

The exporter writes version 2 snapshots. Readers also accept version 1 snapshots, which lack routine and composite metadata. Upgrade readers before regenerating a shared snapshot.

The optional `postgres-catalog-cli` feature provides the `schema-conform-catalog`
binary. Build it with the following command and run it against a local fixture
with the desired schema installed. Set `DATABASE_URL` in the environment when
running the binary. The command uses a PostgreSQL connection without TLS.

Projects that consume the snapshot can set `default-features = false` and
`features = ["postgres-offline"]`.

```sh
cargo install --path . --locked --no-default-features --features postgres-catalog-cli
schema-conform-catalog export
schema-conform-catalog check
```

Both commands default to `db/query-catalog.json` and the `public` namespace.
Repeat `--schema NAME` to select namespaces and use `--output PATH` to override
the path. Export writes a changed snapshot atomically and accepts `--output -`
for standard output. Check compares bytes and exits with an error if the file
is missing or differs.

```rust,no_run
# #[cfg(feature = "postgres-catalog")]
# {
use postgres::{Client, NoTls};
use schema_conform::postgres as pg;

let mut client = Client::connect("host=localhost user=app dbname=app", NoTls)?;
let snapshot = pg::export_query_catalog(&mut client, &["public"])?;
std::fs::write("query-catalog.json", snapshot)?;
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

```rust,no_run
# #[cfg(feature = "postgres-offline")]
# {
use schema_conform::{QueryTypeOptions, Schema, postgres as pg};

let schema = Schema::from_postgres_catalog(&std::fs::read_to_string("query-catalog.json")?)?;
let query = pg::describe_query(
    &schema,
    "SELECT email FROM public.account WHERE id = $1",
    &QueryTypeOptions::default(),
)?;
println!("{:?}", query.row_bound);
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

The snapshot includes tables, partitioned tables, views, materialized views, column types and nullability, enum labels, and signatures of scalar and set-returning functions in the selected namespaces. It also includes composite definitions reached through columns and routine signatures, including arrays and nested fields in other namespaces. It keeps extension and user-defined types by qualified name. View columns are nullable for analysis. Row-bound inference uses immediately enforced primary and unique keys with simple columns and compatible equality semantics. Partial and expression indexes and keys on legacy inheritance parents are excluded from those proofs. Snapshot schemas can only be used for analysis.

To describe the same SQL against multiple schemas or sets of parameter hints, use `postgres::ParsedQuery::parse` once and call `describe` for each analysis.

Include `information_schema` in the namespace list to analyze queries against its views. The snapshot preserves domain types such as `information_schema.sql_identifier`. Use explicit casts to the base type, such as `table_schema::name`, when comparing these columns in analyzed queries.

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

### Preview a PostgreSQL migration

Call `postgres::plan(&mut client, schema_sql, allow_drops)` to inspect the SQL a migration would generate for schemas, enums, tables, columns, indexes, and constraints. For a parsed `Schema`, use `postgres::plan_schema(&mut client, &schema, &options)`. Both read the live catalog in a read-only transaction on an idle connection. They return operations in apply order, a conservative classification for each statement, and any skipped table or column drops. Each operation identifies its action, target, and known dependent drops. These include constraint-owned indexes, column-owned sequences, and triggers on dropped tables. The plan includes obsolete index and constraint drops even when omitted tables and columns are retained.

Routines and triggers appear in `deferred_native_objects`. PostgreSQL can require trial DDL during apply to decide whether to replace these objects or temporarily detach a trigger, so their reconciliation SQL is unavailable in the read-only preview. Check `is_complete()` to see whether the preview covers every declared object type. Each apply call reads the catalog again and computes its own plan. Locks, permissions, dependencies, and existing data can affect execution.

Use `postgres::migrate_schema_with_policy` to check the actual plan before it
runs. The callback receives the plan under the migration's advisory and table
locks, including for a no-op. Return an error to roll the transaction back.
Inspect `deferred_native_objects` before approving any native changes.
Coordinate out-of-band DDL with the advisory lock.

```rust,no_run
# #[cfg(feature = "postgres")]
# fn apply(mut client: ::postgres::Client) -> Result<(), schema_conform::Error> {
# let schema = schema_conform::Schema::parse("CREATE TABLE item (id bigint PRIMARY KEY)", schema_conform::Dialect::Postgres)?;
# let options = schema_conform::MigrationOptions::default();
use schema_conform::{Error, postgres::{self, PostgresMigrationOperationKind}};

postgres::migrate_schema_with_policy(&mut client, &schema, &options, |plan| {
    if !plan.is_complete() || plan.operations.iter().any(|operation| {
        operation.kind == PostgresMigrationOperationKind::DropsObject
            || !operation.implicit_drops.is_empty()
    }) {
        return Err(Error::MigrationPlanRejected("requires review".into()));
    }
    Ok(())
})?;
# Ok(())
# }
```

### Versioned PostgreSQL exceptions

Enable `postgres-exceptions` to accompany the current desired schema with
occasional versioned data fixes, renames, and other explicit steps. Routine
schema changes come from the declarative diff. Use a stable application name
in `ExceptionOptions::new` to select its ledger.

```rust,no_run
# #[cfg(feature = "postgres-exceptions")]
# fn apply(mut client: ::postgres::Client) -> Result<(), schema_conform::Error> {
# use schema_conform::{Dialect, Schema, MigrationOptions};
# let nullable_schema = Schema::parse(
#     "CREATE TABLE item (id bigint PRIMARY KEY, label text NOT NULL, normalized_label text)", Dialect::Postgres,
# )?;
# let desired_schema = Schema::parse(
#     "CREATE TABLE item (id bigint PRIMARY KEY, label text NOT NULL, normalized_label text NOT NULL)", Dialect::Postgres,
# )?;
# let migration_options = MigrationOptions::default();
use schema_conform::postgres::{
    ExceptionAction, ExceptionOptions, ExceptionPhase, ExceptionScope,
    MigrationException, migrate_with_exceptions,
};

let mut options = ExceptionOptions::new("inventory");
options.expand = Some(&nullable_schema);
let backfill = MigrationException {
    version: 1,
    phase: ExceptionPhase::AfterExpand,
    scope: ExceptionScope::UpgradeOnly,
    action: ExceptionAction::Sql(
        "UPDATE public.item SET normalized_label = lower(label)
         WHERE normalized_label IS NULL",
    ),
    check: "SELECT NOT EXISTS (
        SELECT 1 FROM public.item WHERE normalized_label IS NULL
    )",
};
migrate_with_exceptions(
    &mut client, &desired_schema, &migration_options, &options, &[backfill],
)?;
# Ok(())
# }
```

The intermediate schema in this example adds a nullable column. The
exception fills it, then the final schema enforces `NOT NULL`. An intermediate
schema can add objects. Changes to existing columns and removals belong in
the final reconciliation or an explicit exception.

`postgres::migrate_with_exceptions_and_policy` calls the policy before applying
each declarative plan, including a pending expansion. It passes the
`PostgresMigrationPhase` to the callback. Exception SQL follows the phase
order below and can change the schema before planning. A policy error rolls
back earlier transactional changes and ledger records.

- **Order.** Pass the manifest in ascending version order. The runner executes
  `BeforeReconcile` before computing the schema diff. `AfterExpand` requires
  an intermediate schema for pending work. `AfterReconcile` runs against the
  final schema. Versions order work within each phase.
- **History.** Each record stores the version, SHA-256 checksum, timestamp,
  and applied or baselined disposition. A recorded definition is immutable,
  including its SQL, check, scope, and phase. Keep the active history
  contiguous. Once older upgrade paths are retired, omit an archived prefix
  while retaining the database records. `postgres::exception_history` reads
  an application's committed records.
- **Fresh installs and baselines.** `FreshInstall` checks for existing managed
  tables and enums, reconciles directly to the desired schema, and baselines upgrade-only
  exceptions. Use `AllInstalls` for seeds. `BaselineThrough(version)` adopts an
  existing installation only after each pending historical check succeeds.
  Later versions run as normal upgrades.
- **Atomicity.** The runner holds the PostgreSQL migration advisory lock.
  Transactional SQL, declarative changes, and ledger records commit together.
  Each check must return exactly one non-null boolean `true`. Write checks
  as read-only SELECTs. For long backfills or operations requiring separate
  transactions, run the resumable job separately and add a `VerifyOnly`
  exception that checks its completion.

Use trusted maintenance SQL with qualified object names. The runner owns the
transaction and reserves `schema_conform_internal` for its ledger. For
routine bodies with semicolons, use PostgreSQL dollar quoting.

### Supported PostgreSQL definitions

- Ordinary tables and built-in column types, including sized text, numeric types, arrays, serial, and standard identity columns.
- Nullability, simple literal defaults, `CURRENT_DATE` on dates, current clock defaults on times, and `CURRENT_TIMESTAMP` on timestamp columns. Native PostgreSQL also supports `TIME` literals without time zone, empty `JSONB` array and object literals, and `EXTRACT(EPOCH FROM CURRENT_TIMESTAMP)::bigint` defaults.
- Primary keys, unique constraints, foreign keys with explicit referenced columns, and `CHECK` constraints.
- Named B-tree indexes using default operator classes and collations, including partial and expression indexes.
- Ordered enums declared with `CREATE TYPE ... AS ENUM`, including additive updates to their labels.
- References to externally installed types registered with `Schema::parse_postgres_with_external_types`, including column modifiers such as `geography(POINT, 4326)`.
- Column type changes that PostgreSQL can apply without a custom conversion expression.

Declare enum types before the tables that reference them. Reconciliation preserves existing enum label order and supports inserting new labels at a declared position. Use an explicit migration for label removal or reordering. When a change uses a new label of an existing enum in DDL or data, apply the label addition in a separate migration before applying the dependent change. PostgreSQL makes the added label usable after commit. [PostgreSQL `ALTER TYPE`](https://www.postgresql.org/docs/current/sql-altertype.html)

Register external types by schema-qualified name and install them before reconciliation. The adapter checks their presence and leaves their definitions under external ownership. Extension-owned tables are excluded from reconciliation of omitted tables in managed namespaces. PostgreSQL-only types, defaults, checks, and advanced indexes require a PostgreSQL migration target.

Declare an unvalidated check separately with `ALTER TABLE [ONLY] ... ADD CONSTRAINT ... CHECK (...) NOT VALID` after declaring the table. PostgreSQL enforces the check on new writes and skips scanning historical rows. The same check declared inline requests validation of existing rows and preserves the live constraint. An unvalidated declaration also accepts a matching validated check. [PostgreSQL `ALTER TABLE`](https://www.postgresql.org/docs/17/sql-altertable.html)

The expression subset includes comparisons, `IN`, `BETWEEN`, boolean logic, arithmetic, and common functions such as `lower`, `upper`, and `length` on text or `bytea`. Unsupported live expressions stop reconciliation of the declared table. Include the checks and indexes you want to keep in its desired schema. Reconciliation drops obsolete supported checks and indexes even when `allow_drops` is false.

Unqualified object names resolve to `public`. Use schema-qualified names for other namespaces. Native PostgreSQL schemas accept `CREATE FUNCTION`, `CREATE PROCEDURE`, and `CREATE TRIGGER` on tables. Developers handle data backfills, renames, and custom type conversions separately.

PostgreSQL matches each routine by schema, name, and input argument types and matches each trigger by table and name. A compatible routine change uses `CREATE OR REPLACE`. If PostgreSQL requires recreation, the migration drops the routine with `RESTRICT` and restores its owner, grants, and comment. Other dependencies can block the drop and roll back the transaction. Declare routines in dependency order. The adapter applies trigger definitions after routines, preserves literal trigger arguments in order, and restores a trigger's enabled state and comment when replacing it.

Migration calls on the same database serialize using a transaction-scoped advisory lock. Coordinate external schema changes with migration runs, especially operations that replace or rename entire schemas.

### Parking-payment V60 reconciliation fixture

Run the fixture with a parking-payment checkout containing migrations V1 through V60 and a PostgreSQL 17 image with PostGIS. The runner uses Bash, Python 3.10 or later, `shasum`, Docker, and Cargo.

```sh
tests/fixtures/parking_v60/run.sh /path/to/parking-payment POSTGIS_17_IMAGE
```

The runner hashes and replays the 60 migration files on disposable PostgreSQL, then generates the declarative schema from a schema-only dump. It previews and applies reconciliation to the replayed database and checks that rows, sequences, and schema definitions are preserved. It compares the fresh installation against a PostgreSQL restore of the same dump so both catalogs have been parsed as fresh definitions. The parking-payment checkout supplies the SQL at runtime. The runner removes its temporary files and databases when it exits.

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

Run the exception ledger integration suite against a disposable PostgreSQL
database with `cargo test --features postgres-exceptions --test postgres_exceptions -- --ignored`.

`cargo test` runs unit tests and the in-memory SQLite integration suite. Run `cargo test --no-default-features --features postgres-offline` to test PostgreSQL query inference and catalog snapshot import without database drivers. Run `cargo test --features query-analysis` to include query inference with the default database adapters. To run the PostgreSQL migrations and query metadata comparisons, point `SCHEMA_CONFORM_TEST_DATABASE_URL` at a disposable PostgreSQL 15 or newer database and run `cargo test --features query-analysis --test postgres_migration --test query_inference -- --ignored`. To run the MariaDB integration suite, set `SCHEMA_CONFORM_TEST_MARIADB_URL` to a disposable MariaDB server with credentials that can create and drop test databases, then run `cargo test --test mariadb_migration -- --ignored`.

## License

The original code in `schema_conform` is licensed under
[Zero-Clause BSD (0BSD)](https://opensource.org/license/0bsd). See `LICENSE`.

The generated type and function catalogs contain data from PostgreSQL.
The [PostgreSQL License](https://www.postgresql.org/about/licence/) applies
to that data. When redistributing it, retain the complete notice in
`src/query/postgres/catalog/COPYRIGHT`.
