use std::{future::Future, num::NonZeroU32};

use rowframe::postgres::{
    AsyncPostgresConnection, ExecuteResult, PooledPostgresConnection, PooledResponse,
    PooledResponseRef, PostgresFormat, PostgresFormats, PostgresRowBatches, PostgresTypeOids,
    ToSql, Transaction, TransactionConnection,
};
use rowframe::{Error, Response, RowSource};
use tokio::io::{AsyncRead, AsyncWrite};

type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

/// A PostgreSQL connection or transaction that can run generated queries.
///
/// A query first borrows the connection buffer. Owned single results decode
/// immediately. Only results that need to outlive the call retain the buffer.
///
/// # Write one function for a connection or transaction
///
/// Use this bound when a caller should decide whether a query participates
/// in a transaction. Owned single results can leave the function directly.
/// A borrowing projection must keep its response alive.
///
/// ```no_run
/// use rowframe_query::{Error, QueryExecutor, query_row};
///
/// #[query_row(
///     schema = "examples/db/schema.sql",
///     scalar,
///     queries(exists_for(id: i64) -> one =
///         "SELECT EXISTS (SELECT 1 FROM account WHERE id = $1) AS present"),
/// )]
/// struct Accounts;
///
/// async fn exists(db: &mut impl QueryExecutor, id: i64) -> Result<bool, Error> {
///     Accounts::exists_for(db, id).await
/// }
/// ```
///
/// # Buffer ownership
///
/// A direct connection lends its receive vector. A pooled connection can
/// transfer the vector to the retained response. This releases the connection
/// while an iterator or a [`SingleRow`](crate::SingleRow) still holds the data.
/// A batch reader always holds an exclusive borrow until the portal is closed
/// or the reader is dropped.
///
/// Applications normally use the supplied implementations. Custom executors
/// must implement the transport methods as well as the associated
/// response type. They must preserve parameter order, per-column formats
/// and the result bytes for the full lifetime of each retained response.
pub trait QueryExecutor: Send {
    /// Result storage for lazy or borrowing projections.
    ///
    /// Each row borrows this storage. A pooled implementation can own the
    /// underlying bytes even when the connection itself is short-lived.
    type Response<'conn>: RowSource
    where
        Self: 'conn;

    /// Storage returned directly by [`query_buffer`](Self::query_buffer).
    /// Generated code can decode an owned single result here and release
    /// the borrow without detaching the receive buffer.
    type Buffer<'conn>: RowSource
    where
        Self: 'conn;

    /// Async transport used when a portal fetches subsequent batches.
    type Stream: AsyncRead + AsyncWrite + Unpin + Send;

    /// Execute a buffered query with the supplied positional parameters.
    ///
    /// Return rows in server order using the requested wire formats.
    /// The generated method can decode immediately or pass this buffer to
    /// [`retain`](Self::retain) for a lazy or borrowing projection.
    ///
    /// # Errors
    ///
    /// Propagate encoding, transport, server and response framing errors.
    fn query_buffer<'conn>(
        &'conn mut self,
        sql: &'static str,
        params: Params<'_>,
        formats: PostgresFormats<'static>,
    ) -> impl Future<Output = Result<Self::Buffer<'conn>, Error>> + Send;

    /// Turn the active buffer into storage for a retained result.
    ///
    /// Direct connections return the original borrow. Pooled connections
    /// transfer the allocation so that another query can start immediately.
    ///
    /// # Errors
    ///
    /// A pooled connection can fail to reserve space for bytes already
    /// read beyond the end of this response.
    fn retain<'conn>(buffer: Self::Buffer<'conn>) -> Result<Self::Response<'conn>, Error>
    where
        Self: 'conn;

    /// Execute a static binary query and retain its response.
    #[doc(hidden)]
    fn execute<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        params: [&(dyn ToSql + Sync); N],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
        async move {
            let buffer = self
                .query_buffer(sql, &params, PostgresFormat::Binary.into())
                .await?;
            Self::retain(buffer)
        }
    }

    /// Run a command without a row projection and return its command tag
    /// and affected-row count. Parameters are bound in array order.
    ///
    /// # Errors
    ///
    /// Returns an error if binding or execution fails, or the response
    /// does not match a command result.
    fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        params: [&(dyn ToSql + Sync); N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send;

    /// Resolve the scalar OID and any associated array OID for a custom
    /// type on the current database session. A transaction can see type
    /// definitions that will disappear if it rolls back.
    ///
    /// # Errors
    ///
    /// Propagate lookup failures, including a missing type or namespace.
    fn type_oids(
        &mut self,
        schema: &'static str,
        name: &'static str,
    ) -> impl Future<Output = Result<PostgresTypeOids, Error>> + Send;

    /// Open a portal and fetch its first batch. The reader holds the
    /// connection until it is dropped. Consume every batch or explicitly
    /// close the reader before releasing a suspended portal.
    ///
    /// # Errors
    ///
    /// The row limit must fit a positive PostgreSQL `int4`. Initial
    /// binding and execution errors are returned here. Later fetch or
    /// decode failures surface while reading the result.
    fn start_batches<'conn>(
        &'conn mut self,
        sql: &'static str,
        params: Params<'_>,
        formats: PostgresFormats<'static>,
        batch_size: NonZeroU32,
    ) -> impl Future<Output = Result<PostgresRowBatches<'conn, Self::Stream>, Error>> + Send;
}

// Direct and pooled connections have the same transport API, but different
// return lifetimes. Keep buffer ownership explicit in their implementations.
macro_rules! connection_methods {
    () => {
        type Stream = S;

        fn query_buffer<'conn>(
            &'conn mut self,
            sql: &'static str,
            params: Params<'_>,
            formats: PostgresFormats<'static>,
        ) -> impl Future<Output = Result<Self::Buffer<'conn>, Error>> + Send {
            self.query_cached_with_formats(sql, params, formats)
        }

        async fn execute_command<const N: usize>(
            &mut self,
            sql: &'static str,
            params: [&(dyn ToSql + Sync); N],
        ) -> Result<ExecuteResult, Error> {
            self.execute_cached(sql, &params).await
        }

        fn type_oids(
            &mut self,
            schema: &'static str,
            name: &'static str,
        ) -> impl Future<Output = Result<PostgresTypeOids, Error>> + Send {
            self.resolve_type_oids(schema, name)
        }

        fn start_batches<'conn>(
            &'conn mut self,
            sql: &'static str,
            params: Params<'_>,
            formats: PostgresFormats<'static>,
            batch_size: NonZeroU32,
        ) -> impl Future<Output = Result<PostgresRowBatches<'conn, S>, Error>> + Send {
            self.query_batches_with_formats(sql, params, formats, batch_size)
        }
    };
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> QueryExecutor for AsyncPostgresConnection<'_, S> {
    type Response<'conn>
        = Response<'conn>
    where
        Self: 'conn;
    type Buffer<'conn>
        = Response<'conn>
    where
        Self: 'conn;

    connection_methods!();

    fn retain<'conn>(buffer: Self::Buffer<'conn>) -> Result<Self::Response<'conn>, Error>
    where
        Self: 'conn,
    {
        Ok(buffer)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> QueryExecutor for PooledPostgresConnection<S> {
    type Response<'conn>
        = PooledResponse<'static>
    where
        Self: 'conn;
    type Buffer<'conn>
        = PooledResponseRef<'conn, 'static>
    where
        Self: 'conn;

    connection_methods!();

    fn retain<'conn>(buffer: Self::Buffer<'conn>) -> Result<Self::Response<'conn>, Error>
    where
        Self: 'conn,
    {
        buffer.take_buffer()
    }
}

impl<C: TransactionConnection + QueryExecutor> QueryExecutor for Transaction<'_, C> {
    type Response<'conn>
        = C::Response<'conn>
    where
        Self: 'conn;
    type Buffer<'conn>
        = C::Buffer<'conn>
    where
        Self: 'conn;
    type Stream = C::Stream;

    fn query_buffer<'conn>(
        &'conn mut self,
        sql: &'static str,
        params: Params<'_>,
        formats: PostgresFormats<'static>,
    ) -> impl Future<Output = Result<Self::Buffer<'conn>, Error>> + Send {
        self.connection_mut().query_buffer(sql, params, formats)
    }

    fn retain<'conn>(buffer: Self::Buffer<'conn>) -> Result<Self::Response<'conn>, Error>
    where
        Self: 'conn,
    {
        C::retain(buffer)
    }

    fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        params: [&(dyn ToSql + Sync); N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
        self.connection_mut().execute_command(sql, params)
    }

    fn type_oids(
        &mut self,
        schema: &'static str,
        name: &'static str,
    ) -> impl Future<Output = Result<PostgresTypeOids, Error>> + Send {
        self.connection_mut().type_oids(schema, name)
    }

    fn start_batches<'conn>(
        &'conn mut self,
        sql: &'static str,
        params: Params<'_>,
        formats: PostgresFormats<'static>,
        batch_size: NonZeroU32,
    ) -> impl Future<Output = Result<PostgresRowBatches<'conn, Self::Stream>, Error>> + Send {
        self.connection_mut()
            .start_batches(sql, params, formats, batch_size)
    }
}
