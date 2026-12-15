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
pub trait QueryExecutor: Send {
    /// Result storage for lazy or borrowing projections.
    type Response<'conn>: RowSource
    where
        Self: 'conn;

    #[doc(hidden)]
    type Buffer<'conn>: RowSource
    where
        Self: 'conn;

    #[doc(hidden)]
    type Stream: AsyncRead + AsyncWrite + Unpin + Send;

    #[doc(hidden)]
    fn query_buffer<'conn>(
        &'conn mut self,
        sql: &'static str,
        params: Params<'_>,
        formats: PostgresFormats<'static>,
    ) -> impl Future<Output = Result<Self::Buffer<'conn>, Error>> + Send;

    #[doc(hidden)]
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

    #[doc(hidden)]
    fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        params: [&(dyn ToSql + Sync); N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send;

    #[doc(hidden)]
    fn type_oids(
        &mut self,
        schema: &'static str,
        name: &'static str,
    ) -> impl Future<Output = Result<PostgresTypeOids, Error>> + Send;

    #[doc(hidden)]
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
