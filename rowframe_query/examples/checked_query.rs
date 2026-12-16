//! Check the SQL and projection offline. Set ROWFRAME_PG_TCP to run the
//! generated query against a temporary table on a local PostgreSQL server.

use std::{env, error::Error, net::SocketAddr};

use rowframe_query::query_row;
use rowframe_query::rowframe::postgres::{AsyncPostgresConnection, PostgresCredentials};

#[query_row(
    schema = "examples/db/schema.sql",
    queries(by_id(id: i64) = file("examples/db/queries/account_by_id.sql")),
)]
#[derive(Debug, PartialEq)]
struct Account;

fn main() -> Result<(), Box<dyn Error>> {
    // This literal also checks the inferred Rust types, including nullability.
    let expected = Account {
        id: 42,
        email: Some("ada@example.test"),
    };
    let Some(address) = env::var_os("ROWFRAME_PG_TCP") else {
        println!("Checked {expected:?} against the query and schema offline.");
        return Ok(());
    };
    let address: SocketAddr = address
        .to_str()
        .ok_or("invalid PostgreSQL address")?
        .parse()?;
    if !address.ip().is_loopback() {
        return Err("this plaintext example requires a loopback address".into());
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?
        .block_on(lookup(address, expected))
}

async fn lookup(address: SocketAddr, expected: Account<'_>) -> Result<(), Box<dyn Error>> {
    let user = env::var("ROWFRAME_PG_USER")?;
    let database = env::var("ROWFRAME_PG_DATABASE")?;
    let password = env::var("ROWFRAME_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: &user,
        database: &database,
        password: password.as_deref().map(str::as_bytes),
    };
    let mut buffer = Vec::with_capacity(4096);
    let mut db = AsyncPostgresConnection::connect_tcp(address, credentials, &mut buffer).await?;
    db.execute(
        "CREATE TEMP TABLE account (id bigint PRIMARY KEY, email text)",
        &[],
    )
    .await?;
    db.execute(
        "INSERT INTO pg_temp.account VALUES ($1, $2)",
        &[&expected.id, &expected.email],
    )
    .await?;

    let row = Account::by_id(&mut db, expected.id)
        .await?
        .ok_or("account missing")?;
    let account = row.project()?;
    assert_eq!(account, expected);
    println!("{account:?}");
    Ok(())
}
