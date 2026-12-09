use std::{array, future::Future};

use rowframe::postgres::{
    self, AsyncPostgresConnection, EncodedParameter, ExecuteResult, ParamType, ParameterBuffer,
    PooledPostgresConnection, PooledResponse, PostgresFormat, PostgresFormats, PostgresTypeOids,
    Transaction, TransactionConnection,
};
#[cfg(feature = "sqlite-async")]
use rowframe::sqlite::{AsyncSqliteConnection, AsyncSqliteResponse, AsyncSqliteTransaction};
use rowframe::{Error, Response, RowSource};
use tokio::io::{AsyncRead, AsyncWrite};

#[doc(hidden)]
#[cfg(not(feature = "sqlite"))]
pub trait Parameter: postgres::ToSql + Sync {}

#[cfg(not(feature = "sqlite"))]
impl<T: postgres::ToSql + Sync> Parameter for T {}

#[doc(hidden)]
#[cfg(feature = "sqlite")]
pub trait Parameter: postgres::ToSql + rowframe::sqlite::ToSql + Sync {}

#[cfg(feature = "sqlite")]
impl<T: postgres::ToSql + rowframe::sqlite::ToSql + Sync> Parameter for T {}

/// PostgreSQL type information supplied by the query analyzer for a binding.
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SqlParameterType {
    Inferred,
    Builtin(ParamType),
    Named {
        schema: &'static str,
        name: &'static str,
    },
    #[cfg(feature = "postgres-array")]
    NamedArray {
        schema: &'static str,
        name: &'static str,
    },
}

/// Executes a generated query using a backend's native response buffer.
///
/// Direct PostgreSQL and synchronous SQLite responses borrow the connection's buffer.
/// Pooled PostgreSQL and async SQLite responses own their buffers, allowing
/// the connection to be reused while the response is still live.
pub trait QueryExecutor {
    /// The source of rows for this connection.
    type Response<'conn>: RowSource
    where
        Self: 'conn;

    /// Execute SQL with the generated bindings in placeholder order.
    ///
    /// SQLite adapters use the optional dialect-specific statement.
    #[doc(hidden)]
    fn execute<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send;

    /// Execute with PostgreSQL codec types inferred by the macro.
    #[doc(hidden)]
    fn execute_with_types<'conn, const N: usize>(
        &'conn mut self,
        _sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        _params: [&(dyn postgres::ToSql + Sync); N],
        _types: [SqlParameterType; N],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
        async {
            Err(Error::Unsupported(
                "this query's argument codecs require a PostgreSQL executor",
            ))
        }
    }

    /// Execute a typed query whose explicit SQLite override uses native binds.
    #[doc(hidden)]
    #[cfg(feature = "sqlite")]
    fn execute_with_portable_types<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
        types: [SqlParameterType; N],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
        let params = params.map(|param| param as &(dyn postgres::ToSql + Sync));
        self.execute_with_types(sql, sqlite_sql, params, types)
    }

    /// Execute SQL with analyzer-provided bindings and per-column wire formats.
    #[doc(hidden)]
    fn execute_with_formats<'conn, const N: usize>(
        &'conn mut self,
        _sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        _params: [&(dyn postgres::ToSql + Sync); N],
        _types: [SqlParameterType; N],
        _formats: &'static [PostgresFormat],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
        async {
            Err(Error::Unsupported(
                "this query's result formats require a PostgreSQL executor",
            ))
        }
    }

    /// Execute a statement without a row projection.
    #[doc(hidden)]
    fn execute_command<const N: usize>(
        &mut self,
        _sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        _params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
        std::future::ready(Err(Error::Unsupported(
            "this executor does not provide command results",
        )))
    }

    /// Execute a command using PostgreSQL-specific parameter types.
    #[doc(hidden)]
    fn execute_command_with_types<const N: usize>(
        &mut self,
        _sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        _params: [&(dyn postgres::ToSql + Sync); N],
        _types: [SqlParameterType; N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
        std::future::ready(Err(Error::Unsupported(
            "this command's argument codecs require a PostgreSQL executor",
        )))
    }

    /// Execute a typed command whose explicit SQLite override uses native binds.
    #[doc(hidden)]
    #[cfg(feature = "sqlite")]
    fn execute_command_with_portable_types<const N: usize>(
        &mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
        types: [SqlParameterType; N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
        let params = params.map(|param| param as &(dyn postgres::ToSql + Sync));
        self.execute_command_with_types(sql, sqlite_sql, params, types)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> QueryExecutor for AsyncPostgresConnection<'_, S> {
    type Response<'conn>
        = Response<'conn>
    where
        Self: 'conn;

    async fn execute<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> Result<Self::Response<'conn>, Error> {
        let params = params.map(|param| param as &(dyn postgres::ToSql + Sync));
        self.query_cached(sql, &params).await
    }

    async fn execute_with_types<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
    ) -> Result<Self::Response<'conn>, Error> {
        let types = resolve_types(self, types).await?;
        let params = resolved_parameters(params, types);
        self.query_cached(sql, &parameter_refs(&params)).await
    }

    async fn execute_with_formats<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
        formats: &'static [PostgresFormat],
    ) -> Result<Self::Response<'conn>, Error> {
        let types = resolve_types(self, types).await?;
        let params = resolved_parameters(params, types);
        self.query_cached_with_formats(
            sql,
            &parameter_refs(&params),
            PostgresFormats::PerColumn(formats),
        )
        .await
    }

    async fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> Result<ExecuteResult, Error> {
        let params = params.map(|param| param as &(dyn postgres::ToSql + Sync));
        self.execute_cached(sql, &params).await
    }

    async fn execute_command_with_types<const N: usize>(
        &mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
    ) -> Result<ExecuteResult, Error> {
        let types = resolve_types(self, types).await?;
        let params = resolved_parameters(params, types);
        self.execute_cached(sql, &parameter_refs(&params)).await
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
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> Result<Self::Response<'conn>, Error> {
        let params = params.map(|param| param as &(dyn postgres::ToSql + Sync));
        self.query_cached(sql, &params).await?.take_buffer()
    }

    async fn execute_with_types<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
    ) -> Result<Self::Response<'conn>, Error> {
        let types = resolve_types(self, types).await?;
        let params = resolved_parameters(params, types);
        self.query_cached(sql, &parameter_refs(&params))
            .await?
            .take_buffer()
    }

    async fn execute_with_formats<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
        formats: &'static [PostgresFormat],
    ) -> Result<Self::Response<'conn>, Error> {
        let types = resolve_types(self, types).await?;
        let params = resolved_parameters(params, types);
        self.query_cached_with_formats(
            sql,
            &parameter_refs(&params),
            PostgresFormats::PerColumn(formats),
        )
        .await?
        .take_buffer()
    }

    async fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> Result<ExecuteResult, Error> {
        let params = params.map(|param| param as &(dyn postgres::ToSql + Sync));
        self.execute_cached(sql, &params).await
    }

    async fn execute_command_with_types<const N: usize>(
        &mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] _sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
    ) -> Result<ExecuteResult, Error> {
        let types = resolve_types(self, types).await?;
        let params = resolved_parameters(params, types);
        self.execute_cached(sql, &parameter_refs(&params)).await
    }
}

impl<C: TransactionConnection + QueryExecutor> QueryExecutor for Transaction<'_, C> {
    type Response<'conn>
        = C::Response<'conn>
    where
        Self: 'conn;

    fn execute<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
        QueryExecutor::execute(
            self.connection_mut(),
            sql,
            #[cfg(feature = "sqlite")]
            sqlite_sql,
            params,
        )
    }

    fn execute_with_types<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
        self.connection_mut().execute_with_types(
            sql,
            #[cfg(feature = "sqlite")]
            sqlite_sql,
            params,
            types,
        )
    }

    fn execute_with_formats<'conn, const N: usize>(
        &'conn mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
        formats: &'static [PostgresFormat],
    ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
        self.connection_mut().execute_with_formats(
            sql,
            #[cfg(feature = "sqlite")]
            sqlite_sql,
            params,
            types,
            formats,
        )
    }

    fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
        self.connection_mut().execute_command(
            sql,
            #[cfg(feature = "sqlite")]
            sqlite_sql,
            params,
        )
    }

    fn execute_command_with_types<const N: usize>(
        &mut self,
        sql: &'static str,
        #[cfg(feature = "sqlite")] sqlite_sql: Option<&'static str>,
        params: [&(dyn postgres::ToSql + Sync); N],
        types: [SqlParameterType; N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
        self.connection_mut().execute_command_with_types(
            sql,
            #[cfg(feature = "sqlite")]
            sqlite_sql,
            params,
            types,
        )
    }
}

trait TypeResolver {
    fn type_oids(
        &mut self,
        schema: &'static str,
        name: &'static str,
    ) -> impl Future<Output = Result<PostgresTypeOids, Error>> + Send;
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> TypeResolver for AsyncPostgresConnection<'_, S> {
    fn type_oids(
        &mut self,
        schema: &'static str,
        name: &'static str,
    ) -> impl Future<Output = Result<PostgresTypeOids, Error>> + Send {
        self.resolve_type_oids(schema, name)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> TypeResolver for PooledPostgresConnection<S> {
    fn type_oids(
        &mut self,
        schema: &'static str,
        name: &'static str,
    ) -> impl Future<Output = Result<PostgresTypeOids, Error>> + Send {
        self.resolve_type_oids(schema, name)
    }
}

async fn resolve_types<const N: usize>(
    executor: &mut (impl TypeResolver + Send),
    types: [SqlParameterType; N],
) -> Result<[ResolvedType; N], Error> {
    let inferred = ResolvedType::Scalar(ParamType::Infer);
    let mut resolved = [inferred; N];
    for (index, requested) in types.iter().enumerate() {
        let (schema, name) = match *requested {
            SqlParameterType::Inferred => continue,
            SqlParameterType::Builtin(ty) => {
                resolved[index] = ResolvedType::Scalar(ty);
                continue;
            }
            SqlParameterType::Named { schema, name } => (schema, name),
            #[cfg(feature = "postgres-array")]
            SqlParameterType::NamedArray { schema, name } => (schema, name),
        };
        if resolved[index] != inferred {
            continue;
        }

        let found = executor.type_oids(schema, name).await?;
        let scalar = SqlParameterType::Named { schema, name };
        #[cfg(feature = "postgres-array")]
        let array = SqlParameterType::NamedArray { schema, name };
        // One lookup supplies every slot that uses this type or its array.
        for (requested, slot) in types[index..].iter().zip(&mut resolved[index..]) {
            if *requested == scalar {
                *slot = ResolvedType::Scalar(found.scalar);
            }
            #[cfg(feature = "postgres-array")]
            if *requested == array {
                let array = found.array.ok_or(Error::InvalidInput(
                    "registered PostgreSQL type has no array type",
                ))?;
                *slot = ResolvedType::Array {
                    array,
                    element: found.scalar,
                };
            }
        }
    }
    Ok(resolved)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResolvedType {
    Scalar(ParamType),
    #[cfg(feature = "postgres-array")]
    Array {
        array: ParamType,
        element: ParamType,
    },
}

struct ResolvedParameter<'a> {
    value: &'a (dyn postgres::ToSql + Sync),
    ty: ResolvedType,
}

impl postgres::ToSql for ResolvedParameter<'_> {
    fn encode<'a>(&'a self, out: &mut ParameterBuffer<'_>) -> Result<EncodedParameter<'a>, Error> {
        match self.ty {
            ResolvedType::Scalar(ParamType::Infer) => self.value.encode(out),
            ResolvedType::Scalar(ty) => self.value.encode_for(ty, out),
            #[cfg(feature = "postgres-array")]
            ResolvedType::Array { array, element } => out.encode_array(self.value, array, element),
        }
    }
}

fn resolved_parameters<'a, const N: usize>(
    params: [&'a (dyn postgres::ToSql + Sync); N],
    types: [ResolvedType; N],
) -> [ResolvedParameter<'a>; N] {
    array::from_fn(|index| ResolvedParameter {
        value: params[index],
        ty: types[index],
    })
}

fn parameter_refs<'a, const N: usize>(
    params: &'a [ResolvedParameter<'_>; N],
) -> [&'a (dyn postgres::ToSql + Sync); N] {
    array::from_fn(|index| &params[index] as &(dyn postgres::ToSql + Sync))
}

#[cfg(feature = "sqlite")]
macro_rules! use_sqlite_bindings {
    () => {
        fn execute_with_portable_types<'conn, const N: usize>(
            &'conn mut self,
            sql: &'static str,
            sqlite_sql: Option<&'static str>,
            params: [&dyn Parameter; N],
            _types: [SqlParameterType; N],
        ) -> impl Future<Output = Result<Self::Response<'conn>, Error>> + Send {
            QueryExecutor::execute(self, sql, sqlite_sql, params)
        }

        fn execute_command_with_portable_types<const N: usize>(
            &mut self,
            sql: &'static str,
            sqlite_sql: Option<&'static str>,
            params: [&dyn Parameter; N],
            _types: [SqlParameterType; N],
        ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
            QueryExecutor::execute_command(self, sql, sqlite_sql, params)
        }
    };
}

#[cfg(feature = "sqlite")]
impl QueryExecutor for rowframe::sqlite::SqliteConnection<'_> {
    type Response<'conn>
        = Response<'conn>
    where
        Self: 'conn;

    use_sqlite_bindings!();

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

    fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
        let params = params.map(|param| param as &dyn rowframe::sqlite::ToSql);
        std::future::ready(
            self.execute(sqlite_sql.unwrap_or(sql), &params)
                .map(ExecuteResult::from_rows_affected),
        )
    }
}

#[cfg(feature = "sqlite-async")]
impl QueryExecutor for AsyncSqliteConnection {
    type Response<'conn> = AsyncSqliteResponse;

    use_sqlite_bindings!();

    async fn execute<const N: usize>(
        &mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> Result<AsyncSqliteResponse, Error> {
        let params = params.map(|param| param as &(dyn rowframe::sqlite::ToSql + Sync));
        self.query(sqlite_sql.unwrap_or(sql), &params).await
    }

    async fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> Result<ExecuteResult, Error> {
        let params = params.map(|param| param as &(dyn rowframe::sqlite::ToSql + Sync));
        self.execute(sqlite_sql.unwrap_or(sql), &params)
            .await
            .map(ExecuteResult::from_rows_affected)
    }
}

#[cfg(feature = "sqlite-async")]
impl QueryExecutor for AsyncSqliteTransaction<'_> {
    type Response<'conn>
        = AsyncSqliteResponse
    where
        Self: 'conn;

    use_sqlite_bindings!();

    fn execute<const N: usize>(
        &mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<AsyncSqliteResponse, Error>> + Send {
        QueryExecutor::execute(&mut **self, sql, sqlite_sql, params)
    }

    fn execute_command<const N: usize>(
        &mut self,
        sql: &'static str,
        sqlite_sql: Option<&'static str>,
        params: [&dyn Parameter; N],
    ) -> impl Future<Output = Result<ExecuteResult, Error>> + Send {
        QueryExecutor::execute_command(&mut **self, sql, sqlite_sql, params)
    }
}
