//! Check the SQL and projection offline. Set ROWFRAME_PG_TCP or ROWFRAME_PG_SOCKET to run the
//! generated query against a temporary table on a local PostgreSQL server.

use std::{env, error::Error, net::SocketAddr};

use rowframe_query::rowframe::postgres::{AsyncPostgresConnection, PostgresCredentials};
use rowframe_query::{QueryExecutor, query_row};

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
    let tcp = env::var_os("ROWFRAME_PG_TCP");
    let socket = env::var_os("ROWFRAME_PG_SOCKET");
    if tcp.is_none() && socket.is_none() {
        println!("Checked {expected:?} against the query and schema offline.");
        return Ok(());
    }
    let user = env::var("ROWFRAME_PG_USER")?;
    let database = env::var("ROWFRAME_PG_DATABASE")?;
    let password = env::var("ROWFRAME_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: &user,
        database: &database,
        password: password.as_deref().map(str::as_bytes),
    };
    let mut buffer = Vec::with_capacity(4096);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    runtime.block_on(async {
        if let Some(value) = tcp {
            let address: SocketAddr = value
                .to_str()
                .ok_or("invalid PostgreSQL address")?
                .parse()?;
            if !address.ip().is_loopback() {
                return Err("this plaintext example requires a loopback address".into());
            }
            let mut db =
                AsyncPostgresConnection::connect_tcp(address, credentials, &mut buffer).await?;
            return lookup(&mut db, expected).await;
        }
        #[cfg(unix)]
        {
            let mut db =
                AsyncPostgresConnection::connect_unix(socket.unwrap(), credentials, &mut buffer)
                    .await?;
            lookup(&mut db, expected).await
        }
        #[cfg(not(unix))]
        Err("Unix sockets require a Unix platform".into())
    })
}

async fn lookup(db: &mut impl QueryExecutor, expected: Account<'_>) -> Result<(), Box<dyn Error>> {
    db.execute_command(
        "CREATE TEMP TABLE account (id bigint PRIMARY KEY, email text)",
        [],
    )
    .await?;
    db.execute_command(
        "INSERT INTO pg_temp.account VALUES ($1, $2)",
        [&expected.id, &expected.email],
    )
    .await?;

    let row = Account::by_id(db, expected.id)
        .await?
        .ok_or("account missing")?;
    let account = row.project()?;
    assert_eq!(account, expected);
    println!("{account:?}");
    Ok(())
}
