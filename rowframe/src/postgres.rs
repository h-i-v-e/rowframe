//! PostgreSQL sessions, parameter encoders and result formats.
//!
//! # Connect and prepare
//!
//! On Unix, pass a complete socket filename to `PostgresConnection::connect_unix`.
//! For network connections choose a TCP or TLS constructor and supply
//! [`PostgresCredentials`]. The direct connection borrows the receive vector
//! for its lifetime. Give it an initial capacity suitable for a typical result.
//!
//! ```no_run
//! # #[cfg(unix)]
//! # {
//! use rowframe::{Connection, Statement, postgres::PostgresConnection};
//!
//! let mut buffer = Vec::with_capacity(64 * 1024);
//! let mut db = PostgresConnection::connect_unix(
//!     "/tmp/.s.PGSQL.5432", "app", "app", &mut buffer,
//! )?;
//! let mut statement = db.prepare("SELECT $1::bigint + 1")?;
//! for id in [10_i64, 20] {
//!     let next: i64 = statement.query_scalar(&[&id])?;
//!     assert_eq!(next, id + 1);
//! }
//! # }
//! # Ok::<(), rowframe::Error>(())
//! ```
//!
//! # Wire types
//!
//! Ordinary queries request binary results. Select [`PostgresFormat`] or
//! [`PostgresFormats`] on the raw interfaces when a codec needs text or a
//! mix of formats. Match each Rust decoder to the SQL expression. Equal
//! payload widths alone cannot distinguish many PostgreSQL types.
//!
//! Use [`ParamType`] and [`types`] to describe inputs explicitly. An encoder
//! can borrow value bytes or write to a reusable [`ParameterBuffer`].
//! Inspect [`PostgresError::sqlstate`] for structured server failures.
//!
//! # Asynchronous sessions
//!
//! The `postgres-async` feature provides `AsyncPostgresConnection` for a
//! caller-owned vector and `PooledPostgresConnection` for detachable results.
//! Both have a per-session prepared statement cache for static SQL. Use a
//! dedicated `PostgresListener` for notifications. Finish transactions and
//! close suspended batch readers before reusing a session. Cancelling a query
//! during an exchange can close the connection to preserve protocol safety.

#[cfg(feature = "postgres-array")]
mod array;
mod auth;
mod blocking;
mod blocking_transaction;
mod encode;
mod error;
#[cfg(feature = "postgres-interval")]
mod interval;
mod param;
#[cfg(feature = "postgres-postgis")]
pub mod postgis;
mod receive;
mod transaction_control;
pub mod types;

#[cfg(any(
    feature = "uuid",
    feature = "chrono",
    feature = "decimal",
    feature = "json"
))]
mod codec;

#[cfg(feature = "postgres-async")]
mod asynchronous;
#[cfg(feature = "postgres-async")]
mod batches;
#[cfg(feature = "postgres-async")]
mod buffer_pool;
#[cfg(feature = "postgres-config")]
mod config;
#[cfg(feature = "postgres-deadpool")]
pub mod deadpool;
#[cfg(feature = "postgres-async")]
mod listener;
#[cfg(feature = "postgres-async")]
mod pipeline;
#[cfg(feature = "postgres-async")]
mod pooled;
#[cfg(feature = "postgres-async")]
mod statement_cache;
#[cfg(feature = "postgres-tls")]
mod tls;
#[cfg(feature = "postgres-async")]
mod transaction;
#[cfg(feature = "postgres-async")]
mod type_cache;
#[cfg(feature = "postgres-async")]
mod typed_query;

pub use crate::field::{FieldFormat as PostgresFormat, FieldFormats as PostgresFormats};
#[cfg(feature = "postgres-array")]
pub use array::{PgArray, PgArrayDimension, PgArrayRef};
#[cfg(feature = "postgres-async")]
pub use asynchronous::{AsyncPostgresConnection, AsyncPostgresStatement};
#[cfg(feature = "postgres-async")]
pub use batches::{PostgresRowBatches, TypedPostgresRowBatches};
pub use blocking::{PostgresConnection, PostgresStatement};
pub use blocking_transaction::BlockingTransaction;
#[cfg(feature = "postgres-async")]
pub use buffer_pool::{BufferPool, PooledResponse};
#[cfg(feature = "postgres-config")]
pub use config::{
    PostgresConnectionConfig, PostgresConnectionDefaults, PostgresConnectionOptions, PostgresHost,
    PostgresSslMode, PostgresStream, PostgresTransport,
};
pub use error::PostgresError;
#[cfg(feature = "postgres-interval")]
pub use interval::PgInterval;
#[cfg(feature = "postgres-async")]
pub use listener::{PostgresListener, PostgresNotification};
pub use param::{EncodedParameter, Param, ParamType, ParameterBuffer, ToSql};
#[cfg(feature = "postgres-async")]
pub use pipeline::{PipelineResponse, PipelineResults, PostgresPipeline};
#[cfg(feature = "postgres-async")]
pub use pooled::{PooledPostgresConnection, PooledPostgresStatement, PooledResponseRef};
pub use receive::{ExecuteResult, PostgresTransactionStatus};
#[cfg(feature = "postgres-tls")]
pub use tls::PostgresTlsConfig;
#[cfg(feature = "postgres-async")]
pub use transaction::{Transaction, TransactionConnection, TransactionFinishError};
pub use transaction_control::{IsolationLevel, TransactionOptions};
#[cfg(feature = "postgres-async")]
pub use type_cache::PostgresTypeOids;

use crate::{Error, validate_sql};

use self::encode::Part;
use self::receive::Phase;

/// Credentials used during PostgreSQL startup.
#[derive(Clone, Copy)]
pub struct PostgresCredentials<'a> {
    /// PostgreSQL role to authenticate as.
    pub user: &'a str,
    /// Initial PostgreSQL database.
    pub database: &'a str,
    /// A password or, over verified TLS, a database authentication token.
    pub password: Option<&'a [u8]>,
}

/// Optional session settings sent in the PostgreSQL startup message.
#[derive(Clone, Copy, Default)]
pub struct PostgresStartupOptions<'a> {
    /// PostgreSQL command-line options, such as `-c statement_timeout=5000`.
    pub options: Option<&'a str>,
    /// Initial value of PostgreSQL's `application_name` setting.
    pub application_name: Option<&'a str>,
}

fn query_message<'a>(
    sql: &'a str,
    params: &'a [EncodedParameter<'a>],
    buffer: &'a [u8],
    formats: PostgresFormats<'a>,
) -> Result<impl Iterator<Item = Part<'a>>, Error> {
    validate_sql(sql)?;
    encode::query(sql, params, buffer, formats)
}

fn prepare_message<'a>(
    sql: &'a str,
    parameter_types: &'a [ParamType],
    close_previous: bool,
) -> Result<(Phase, impl Iterator<Item = Part<'a>>), Error> {
    validate_sql(sql)?;
    let phase = if close_previous {
        Phase::Close
    } else {
        Phase::ParsePrepare
    };
    Ok((
        phase,
        encode::prepare(sql, parameter_types, close_previous)?,
    ))
}

const MAX_IDENTIFIER_BYTES: usize = 63;
const IDENTIFIER_COMMAND_LEN: usize = "ROLLBACK TO SAVEPOINT ".len() + 2 + 2 * MAX_IDENTIFIER_BYTES;

fn identifier_command<'a>(
    prefix: &str,
    name: &str,
    sql: &'a mut [u8; IDENTIFIER_COMMAND_LEN],
) -> Option<&'a str> {
    if !(1..=MAX_IDENTIFIER_BYTES).contains(&name.len()) || name.as_bytes().contains(&0) {
        return None;
    }

    let mut end = prefix.len();
    sql[..end].copy_from_slice(prefix.as_bytes());
    sql[end] = b'"';
    end += 1;
    for byte in name.bytes() {
        if byte == b'"' {
            sql[end] = b'"';
            end += 1;
        }
        sql[end] = byte;
        end += 1;
    }
    sql[end] = b'"';
    Some(std::str::from_utf8(&sql[..=end]).expect("quoting preserves UTF-8"))
}
