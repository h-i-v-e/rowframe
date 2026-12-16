//! Add a nullable column without losing existing rows, then verify that
//! applying the same declaration again leaves the database unchanged.

use rusqlite::Connection;
use schema_conform::sqlite::{SourceDialect, migrate};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE account (id INTEGER PRIMARY KEY, email TEXT);
         INSERT INTO account (id, email) VALUES (1, 'ada@example.test');",
    )?;

    let desired = "CREATE TABLE account (id INTEGER PRIMARY KEY, email TEXT, display_name TEXT)";
    let first = migrate(&mut db, desired, SourceDialect::Sqlite, false)?;
    assert!(first.applied_statements > 0);
    let (email, name): (String, Option<String>) = db.query_row(
        "SELECT email, display_name FROM account WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(email, "ada@example.test");
    assert!(name.is_none());

    let again = migrate(&mut db, desired, SourceDialect::Sqlite, false)?;
    assert_eq!(again.applied_statements, 0);
    println!("Preserved {email} and applied zero statements on the second run.");
    Ok(())
}
