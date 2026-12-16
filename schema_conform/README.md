# schema_conform

Describe the database schema you want in SQL. The selected adapter inspects
the live database, applies the changes and reports what it did. Applying the
same declaration to a matching database executes zero migration statements.

[Migration guide and API](https://docs.rs/schema_conform/) · [Examples](https://github.com/h-i-v-e/rowframe/tree/main/schema_conform/examples)

## Try an in-memory migration

This example reconciles a SQLite database twice. It needs no external
database server. In a new Rust application, add these dependencies.

```toml
[dependencies]
schema_conform = { version = "0.1", default-features = false, features = ["sqlite"] }
rusqlite = "0.43"
```

Save this code as `src/main.rs` and run `cargo run`.

```rust
use rusqlite::Connection;
use schema_conform::sqlite::{SourceDialect, migrate};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = Connection::open_in_memory()?;
    let ddl = "CREATE TABLE account (id INTEGER PRIMARY KEY, email TEXT)";
    let first = migrate(&mut db, ddl, SourceDialect::Sqlite, false)?;
    assert!(first.applied_statements > 0);
    let again = migrate(&mut db, ddl, SourceDialect::Sqlite, false)?;
    assert_eq!(again.applied_statements, 0);
    Ok(())
}
```

From the repository root, run the [migration example](https://github.com/h-i-v-e/rowframe/blob/main/schema_conform/examples/reconcile_sqlite.rs)
to see a column added to a populated table and verify that its rows survive.

```sh
cargo run -p schema_conform --no-default-features --features sqlite --example reconcile_sqlite
```

## Choose an adapter

The default features enable all three adapters. Disable default features
to select only the drivers your application needs.

| Feature | Use |
| --- | --- |
| `postgres` | Preview and apply PostgreSQL schema changes in a transaction |
| `sqlite` | Reconcile SQLite tables, indexes and triggers in a transaction |
| `mariadb` | Apply MariaDB DDL with a report of completed statements on partial failure |
| `postgres-offline` | Infer query parameters, column types and row bounds without a live connection or database drivers when defaults are disabled |

Pass an idle connection to a migration. Leave `allow_drops` disabled initially
and review `skipped_drops` before allowing omitted tables or columns to be
removed. Constraints and indexes can still be replaced with drops disabled.
For PostgreSQL, inspect the proposed DDL with `postgres::plan_schema`.
MariaDB commits each DDL statement separately.

For local database tests, see the [contributor guide](https://github.com/h-i-v-e/rowframe/blob/main/CONTRIBUTING.md#database-tests).

## License

The original code in `schema_conform` is licensed under
[Zero-Clause BSD (0BSD)](https://opensource.org/license/0bsd). See `LICENSE`.

The [PostgreSQL License](https://www.postgresql.org/about/licence/) applies
to the PostgreSQL data in the generated catalogs. Retain the complete notice
in `src/query/postgres/catalog/COPYRIGHT` when redistributing it.
