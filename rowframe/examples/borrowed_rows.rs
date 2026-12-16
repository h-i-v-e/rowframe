//! Read a parameterized query from local PostgreSQL over TCP or a Unix socket.
//! This uses only a SELECT and needs no application tables.

use std::{env, error::Error, net::SocketAddr};

use rowframe::Connection;
use rowframe::postgres::{PostgresConnection, PostgresCredentials};

fn main() -> Result<(), Box<dyn Error>> {
    let user = env::var("ROWFRAME_PG_USER")?;
    let database = env::var("ROWFRAME_PG_DATABASE")?;
    let password = env::var("ROWFRAME_PG_PASSWORD").ok();
    let credentials = PostgresCredentials {
        user: &user,
        database: &database,
        password: password.as_deref().map(str::as_bytes),
    };

    let mut buffer = Vec::with_capacity(4096);
    let mut db = match env::var_os("ROWFRAME_PG_TCP") {
        Some(value) => {
            let address: SocketAddr = value
                .to_str()
                .ok_or("invalid PostgreSQL address")?
                .parse()?;
            if !address.ip().is_loopback() {
                return Err("this plaintext example requires a loopback address".into());
            }
            PostgresConnection::connect_tcp(address, credentials, &mut buffer)?
        }
        #[cfg(unix)]
        None => {
            let path = env::var_os("ROWFRAME_PG_SOCKET")
                .ok_or("set ROWFRAME_PG_TCP or ROWFRAME_PG_SOCKET")?;
            PostgresConnection::connect_unix(path, &user, &database, &mut buffer)?
        }
        #[cfg(not(unix))]
        None => return Err("set ROWFRAME_PG_TCP".into()),
    };
    let response = db.query(
        "SELECT i, CASE WHEN i = 1 THEN $1::text END FROM generate_series(1, 2) AS i ORDER BY i",
        &[&"Ada"],
    )?;
    for row in response.rows() {
        row.require_field_count(2)?;
        let mut fields = row.fields();
        let id: i32 = fields.decode_next()?;
        let name: Option<&str> = fields.decode_next()?;
        println!("{id} {}", name.unwrap_or("(no name)"));
    }

    // No fields are still borrowed, so the next query can reuse the same buffer.
    let count: i64 = db.query_scalar("SELECT count(*) FROM generate_series(1, 2)", &[])?;
    assert_eq!(count, 2);
    Ok(())
}
