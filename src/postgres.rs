mod auth;
mod blocking;
mod encode;
mod receive;

#[cfg(feature = "postgres-async")]
mod asynchronous;
#[cfg(feature = "postgres-async")]
mod pooled;
#[cfg(feature = "postgres-tls")]
mod tls;

#[cfg(feature = "postgres-async")]
pub use asynchronous::{AsyncPostgresConnection, AsyncPostgresStatement};
pub(crate) use blocking::{Database, Statement};
#[cfg(feature = "postgres-async")]
pub use pooled::{PooledPostgresConnection, PooledPostgresStatement};
#[cfg(feature = "postgres-async")]
pub use receive::PostgresTransactionStatus;
#[cfg(feature = "postgres-tls")]
pub use tls::PostgresTlsConfig;
