//! Low-level, blocking PostgreSQL and SQLite queries with reusable result storage.
//!
//! Direct connections borrow a caller-owned `Vec<u8>` and return views into it.
//! Pooled async PostgreSQL connections return responses that own their receive
//! buffer lease. Fields are borrowed from the response in SQL result order.
//!
//! Declared queries supply a column layout in result order. SQLite checks that
//! layout while writing rows. PostgreSQL can also return raw rows without a
//! supplied layout, in either text or binary wire format. Each backend uses its
//! own SQL and placeholder syntax. Both accept the same `Param` values.

#[cfg(any(feature = "sqlite", all(feature = "postgres", unix)))]
use std::path::Path;

#[cfg(feature = "postgres-async")]
mod buffer_pool;
#[cfg(feature = "postgres-deadpool")]
pub mod deadpool;
mod error;
mod field;
mod param_type;
#[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
mod postgres;
mod projection;
mod rows;
#[cfg(feature = "sqlite")]
mod sqlite;

#[cfg(feature = "postgres-async")]
pub use buffer_pool::{BufferPool, PooledResponse};
pub use error::Error;
pub use field::Field;
pub use param_type::ParamType;
#[cfg(feature = "postgres-tls")]
pub use postgres::PostgresTlsConfig;
#[cfg(feature = "postgres-async")]
pub use postgres::{
    AsyncPostgresConnection, AsyncPostgresStatement, PooledPostgresConnection,
    PooledPostgresStatement, PostgresTransactionStatus,
};
pub use projection::{FromRow, RowSource, SingleRow, TypedResponse, TypedRows};
pub use rows::{Fields, Response, Row, Rows};

#[cfg(not(any(
    feature = "sqlite",
    feature = "postgres-tcp",
    all(feature = "postgres", unix)
)))]
compile_error!("enable sqlite, postgres-tcp, or postgres on Unix");

/// The encoding of a field in the result buffer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PostgresFormat {
    /// PostgreSQL's text representation. Supports types with text-only output.
    Text,
    /// PostgreSQL's binary representation. Each type must support binary output.
    Binary,
}

/// The format selection for a raw PostgreSQL query.
#[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PostgresFormats<'a> {
    /// One format for all fields, with the column count read from the wire.
    Uniform(PostgresFormat),
    /// A format per column, in result order.
    PerColumn(&'a [PostgresFormat]),
}

#[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
impl From<PostgresFormat> for PostgresFormats<'_> {
    fn from(format: PostgresFormat) -> Self {
        Self::Uniform(format)
    }
}

/// A declared result layout for SQLite and common binary queries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColumnType {
    /// Big-endian signed 64-bit integer (PostgreSQL `BIGINT`).
    I64,
    /// Big-endian 64-bit floating point (PostgreSQL `DOUBLE PRECISION`).
    F64,
    /// UTF-8 text (PostgreSQL `TEXT`).
    Text,
    /// Raw bytes (PostgreSQL `BYTEA`).
    Blob,
}

impl ColumnType {
    pub(crate) const fn fixed_width(self) -> Option<usize> {
        match self {
            Self::I64 | Self::F64 => Some(8),
            Self::Text | Self::Blob => None,
        }
    }
}

/// A positional parameter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Param<'a> {
    /// SQL `NULL`. A prepared statement supplies the type from its declaration.
    Null,
    /// PostgreSQL `SMALLINT`.
    I16(i16),
    /// PostgreSQL `INTEGER`.
    I32(i32),
    I64(i64),
    /// PostgreSQL `REAL`.
    F32(f32),
    /// Double precision. SQLite rejects `NaN` parameters.
    F64(f64),
    /// PostgreSQL `BOOLEAN`.
    Bool(bool),
    /// UTF-8 text. Embedded NUL bytes are rejected.
    Text(&'a str),
    Blob(&'a [u8]),
    /// Encoded PostgreSQL binary input or a SQLite `BLOB`.
    /// `None` binds SQL `NULL` with the given type.
    TypedBinary {
        ty: ParamType,
        value: Option<&'a [u8]>,
    },
    /// Encoded PostgreSQL text input or a SQLite `TEXT` value.
    /// `None` binds SQL `NULL` with the given type.
    TypedText {
        ty: ParamType,
        value: Option<&'a str>,
    },
}

impl Param<'_> {
    /// Return the type used to bind this value. A plain `Null` uses inference.
    pub const fn param_type(self) -> ParamType {
        match self {
            Self::Null => ParamType::Infer,
            Self::I16(_) => ParamType::SmallInt,
            Self::I32(_) => ParamType::Integer,
            Self::I64(_) => ParamType::BigInt,
            Self::F32(_) => ParamType::Real,
            Self::F64(_) => ParamType::DoublePrecision,
            Self::Bool(_) => ParamType::Boolean,
            Self::Text(_) => ParamType::Text,
            Self::Blob(_) => ParamType::Bytea,
            Self::TypedBinary { ty, .. } | Self::TypedText { ty, .. } => ty,
        }
    }

    fn validate(self) -> Result<(), Error> {
        match self {
            Self::Text(text)
            | Self::TypedText {
                value: Some(text), ..
            } if text.as_bytes().contains(&0) => {
                Err(Error::InvalidInput("text parameter contains NUL"))
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ResultLayout<'a> {
    Declared(&'a [ColumnType]),
    #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
    Postgres(PostgresFormats<'a>),
}

impl<'a> ResultLayout<'a> {
    pub(crate) fn columns(self) -> Option<&'a [ColumnType]> {
        match self {
            Self::Declared(columns) => Some(columns),
            #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
            Self::Postgres(_) => None,
        }
    }

    #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
    pub(crate) fn expected_count(self) -> Option<usize> {
        match self {
            Self::Declared(columns) => Some(columns.len()),
            Self::Postgres(PostgresFormats::PerColumn(formats)) => Some(formats.len()),
            Self::Postgres(PostgresFormats::Uniform(_)) => None,
        }
    }

    pub(crate) fn format(self, _column: usize) -> PostgresFormat {
        match self {
            Self::Declared(_) => PostgresFormat::Binary,
            #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
            Self::Postgres(PostgresFormats::Uniform(format)) => format,
            #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
            Self::Postgres(PostgresFormats::PerColumn(formats)) => formats[_column],
        }
    }

    #[cfg(feature = "sqlite")]
    fn sqlite_columns(self) -> Result<&'a [ColumnType], Error> {
        self.columns()
            .ok_or(Error::Unsupported("raw results require PostgreSQL"))
    }
}

enum Backend {
    #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
    Postgres(postgres::Database),
    #[cfg(feature = "sqlite")]
    Sqlite(sqlite::Database),
}

/// Credentials used during PostgreSQL startup.
#[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
#[derive(Clone, Copy)]
pub struct PostgresCredentials<'a> {
    /// PostgreSQL role to authenticate as.
    pub user: &'a str,
    /// Initial PostgreSQL database.
    pub database: &'a str,
    /// A password or, over verified TLS, a database authentication token.
    pub password: Option<&'a [u8]>,
}

/// A single database connection with reusable result storage.
///
/// The vector's contents are scratch space. Its capacity is reused and grows
/// when additional space is needed.
#[must_use]
pub struct Connection<'buffer> {
    backend: Backend,
    buffer: &'buffer mut Vec<u8>,
}

impl<'buffer> Connection<'buffer> {
    /// Connect over a Unix-domain socket using local peer or trust authentication.
    /// `socket_path` names the socket file itself.
    #[cfg(all(feature = "postgres", unix))]
    pub fn postgres(
        socket_path: impl AsRef<Path>,
        user: &str,
        database: &str,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let backend = Backend::Postgres(postgres::Database::connect(
            socket_path.as_ref(),
            user,
            database,
            buffer,
        )?);
        Ok(Self { backend, buffer })
    }

    /// Connect to a PostgreSQL server with blocking TCP and SCRAM or MD5 authentication.
    #[cfg(feature = "postgres-tcp")]
    pub fn postgres_tcp(
        addr: impl std::net::ToSocketAddrs,
        credentials: PostgresCredentials<'_>,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let backend =
            Backend::Postgres(postgres::Database::connect_tcp(addr, credentials, buffer)?);
        Ok(Self { backend, buffer })
    }

    /// Connect to PostgreSQL over verified TLS on a blocking TCP socket.
    ///
    /// `server_name` is the certificate name to verify. For Aurora, use the
    /// AWS-provided endpoint hostname and the corresponding RDS CA bundle.
    #[cfg(feature = "postgres-tls")]
    pub fn postgres_tls(
        addr: impl std::net::ToSocketAddrs,
        server_name: &str,
        credentials: PostgresCredentials<'_>,
        tls: &PostgresTlsConfig,
        buffer: &'buffer mut Vec<u8>,
    ) -> Result<Self, Error> {
        let backend = Backend::Postgres(postgres::Database::connect_tls(
            addr,
            server_name,
            credentials,
            tls,
            buffer,
        )?);
        Ok(Self { backend, buffer })
    }

    /// Open or create a SQLite database. Use `:memory:` for an in-memory database.
    #[cfg(feature = "sqlite")]
    pub fn sqlite(path: impl AsRef<Path>, buffer: &'buffer mut Vec<u8>) -> Result<Self, Error> {
        let backend = Backend::Sqlite(sqlite::Database::open(path.as_ref())?);
        Ok(Self { backend, buffer })
    }

    /// Execute one SQL statement, with columns declared in result order.
    ///
    /// Use an empty column slice for statements that return no columns. On
    /// success the response borrows the connection and column layout. PostgreSQL
    /// relies on the caller to select the matching SQL types.
    ///
    /// ```compile_fail,E0499
    /// use rowframe::{ColumnType, Connection};
    ///
    /// fn overwrite(connection: &mut Connection<'_>) {
    ///     let columns = [ColumnType::I64];
    ///     let first = connection.query("SELECT CAST(1 AS BIGINT)", &[], &columns).unwrap();
    ///     let _second = connection.query("SELECT CAST(2 AS BIGINT)", &[], &columns).unwrap();
    ///     assert_eq!(first.rows().count(), 1);
    /// }
    /// ```
    pub fn query<'query>(
        &'query mut self,
        sql: &str,
        params: &[Param<'_>],
        columns: &'query [ColumnType],
    ) -> Result<Response<'query>, Error> {
        self.query_layout(sql, params, ResultLayout::Declared(columns))
    }

    /// Execute a PostgreSQL query with the result shape read from the wire.
    ///
    /// Each row supplies its own field count. A single format applies to all
    /// columns. Use `PostgresFormats::PerColumn` to choose formats individually.
    #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
    pub fn query_raw<'query>(
        &'query mut self,
        sql: &str,
        params: &[Param<'_>],
        formats: impl Into<PostgresFormats<'query>>,
    ) -> Result<Response<'query>, Error> {
        self.query_layout(sql, params, ResultLayout::Postgres(formats.into()))
    }

    fn query_layout<'query>(
        &'query mut self,
        sql: &str,
        params: &[Param<'_>],
        layout: ResultLayout<'query>,
    ) -> Result<Response<'query>, Error> {
        validate_sql(sql)?;
        for param in params {
            param.validate()?;
        }
        let range = match &mut self.backend {
            #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
            Backend::Postgres(database) => database.query(self.buffer, sql, params, layout),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(database) => {
                database.query(self.buffer, sql, params, layout.sqlite_columns()?)
            }
        }?;
        Ok(Response::new(&self.buffer[range], layout))
    }

    /// Prepare a statement for repeated execution on this connection.
    ///
    /// Parameter types specify the bind layout up front. The prepared handle
    /// borrows the connection until it is dropped.
    pub fn prepare<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        columns: &'schema [ColumnType],
    ) -> Result<Statement<'conn, 'schema>, Error> {
        self.prepare_layout(sql, parameter_types, ResultLayout::Declared(columns))
    }

    /// Prepare a PostgreSQL statement that reads its result shape from the wire.
    ///
    /// Supply one type per parameter, using [`ParamType::Infer`] to let PostgreSQL
    /// infer a type from the statement. A single format or a per-column list
    /// selects the encoding of the borrowed result fields.
    #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
    pub fn prepare_raw<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        formats: impl Into<PostgresFormats<'schema>>,
    ) -> Result<Statement<'conn, 'schema>, Error> {
        self.prepare_layout(sql, parameter_types, ResultLayout::Postgres(formats.into()))
    }

    fn prepare_layout<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ParamType],
        layout: ResultLayout<'schema>,
    ) -> Result<Statement<'conn, 'schema>, Error> {
        validate_sql(sql)?;
        let backend = match &mut self.backend {
            #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
            Backend::Postgres(database) => {
                Prepared::Postgres(database.prepare(self.buffer, sql, parameter_types)?)
            }
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(database) => {
                layout.sqlite_columns()?;
                Prepared::Sqlite(database.prepare(sql, parameter_types.len())?)
            }
        };
        Ok(Statement {
            backend,
            buffer: self.buffer,
            parameter_types,
            layout,
        })
    }
}

enum Prepared<'conn> {
    #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
    Postgres(postgres::Statement<'conn>),
    #[cfg(feature = "sqlite")]
    Sqlite(sqlite::Statement<'conn>),
}

/// A prepared statement that can be executed repeatedly with fresh parameters.
#[must_use]
pub struct Statement<'conn, 'schema> {
    backend: Prepared<'conn>,
    buffer: &'conn mut Vec<u8>,
    parameter_types: &'schema [ParamType],
    layout: ResultLayout<'schema>,
}

impl Statement<'_, '_> {
    /// Execute with a fresh value for each declared parameter.
    pub fn query(&mut self, params: &[Param<'_>]) -> Result<Response<'_>, Error> {
        validate_parameters(self.parameter_types, params)?;
        let range = match &mut self.backend {
            #[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
            Prepared::Postgres(statement) => statement.query(self.buffer, params, self.layout),
            #[cfg(feature = "sqlite")]
            Prepared::Sqlite(statement) => {
                statement.query(self.buffer, params, self.layout.sqlite_columns()?)
            }
        }?;
        Ok(Response::new(&self.buffer[range], self.layout))
    }
}

pub(crate) fn validate_parameters(
    parameter_types: &[ParamType],
    params: &[Param<'_>],
) -> Result<(), Error> {
    if params.len() != parameter_types.len() {
        return Err(Error::ParameterCount {
            expected: parameter_types.len(),
            actual: params.len(),
        });
    }
    for (parameter, (&param, &expected)) in params.iter().zip(parameter_types).enumerate() {
        param.validate()?;
        let actual = param.param_type();
        if expected != ParamType::Infer && actual != ParamType::Infer && expected != actual {
            return Err(Error::ParameterType {
                parameter,
                expected,
                actual,
            });
        }
    }
    Ok(())
}

pub(crate) fn validate_sql(sql: &str) -> Result<(), Error> {
    if sql.trim().is_empty() {
        return Err(Error::InvalidInput("SQL must contain one statement"));
    }
    if sql.as_bytes().contains(&0) {
        return Err(Error::InvalidInput("SQL contains NUL"));
    }
    Ok(())
}
