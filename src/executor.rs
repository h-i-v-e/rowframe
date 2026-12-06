use std::future::Future;

use rowframe::postgres::{self, AsyncPostgresConnection, PooledPostgresConnection, PooledResponse};
use rowframe::{Error, Response, RowSource};
use tokio::io::{AsyncRead, AsyncWrite};

#[doc(hidden)]
#[cfg(not(feature = "sqlite-test"))]
pub trait Parameter: postgres::ToSql + Sync {}

#[cfg(not(feature = "sqlite-test"))]
impl<T: postgres::ToSql + Sync> Parameter for T {}

#[doc(hidden)]
#[cfg(feature = "sqlite-test")]
pub trait Parameter: postgres::ToSql + rowframe::sqlite::ToSql + Sync {}

#[cfg(feature = "sqlite-test")]
impl<T: postgres::ToSql + rowframe::sqlite::ToSql + Sync> Parameter for T {}

/// Executes a generated query using a backend's native response buffer.
///
/// Direct PostgreSQL and SQLite responses borrow the connection's buffer.
/// Pooled PostgreSQL responses own a buffer lease, allowing the connection
/// to be reused while the response is still live.
pub trait QueryExecutor {
    /// The source of rows for this connection.
    type Response<'conn>: RowSource
    where
        Self: 'conn;

    /// Execute SQL with the generated bindings in placeholder order.
    ///
    /// The SQLite test adapter uses the optional dialect-specific statement.
    #[doc(hidden)]
    fn execute<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send;
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> QueryExecutor for AsyncPostgresConnection<'_, S> {
    type Response<'conn>
        = Response<'conn>
    where
        Self: 'conn;

    async fn execute<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        _sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> Result<Self::Response<'conn>, Error> {
        let params = params.map(|param| param as &(dyn postgres::ToSql + Sync));
        self.query(sql, &params).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> QueryExecutor for PooledPostgresConnection<S> {
    type Response<'conn>
        = PooledResponse<'static>
    where
        Self: 'conn;

    async fn execute<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        _sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> Result<Self::Response<'conn>, Error> {
        let params = params.map(|param| param as &(dyn postgres::ToSql + Sync));
        self.query(sql, &params).await?.take_buffer()
    }
}

#[cfg(feature = "sqlite-test")]
impl QueryExecutor for rowframe::sqlite::SqliteConnection<'_> {
    type Response<'conn>
        = Response<'conn>
    where
        Self: 'conn;

    fn execute<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
        let params = params.map(|param| param as &dyn rowframe::sqlite::ToSql);
        // A current-thread test calls the native SQLite connection inline.
        std::future::ready(rowframe::Connection::query(
            self,
            sqlite_sql.unwrap_or(sql),
            &params,
        ))
    }
}
