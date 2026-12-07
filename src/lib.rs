//! Low-level database queries with borrowed fields and reusable result storage.
//!
//! [Connection] and [Statement] are the shared blocking interfaces.
//! Concrete connections live in their respective backend modules.

mod error;
mod field;
mod projection;
mod rows;

pub mod codec;
#[cfg(any(all(feature = "postgres", unix), feature = "postgres-tcp"))]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;

pub use error::Error;
pub use field::{Field, FieldFormat, FromSql};
pub use projection::{FromRow, RowSource, SingleRow, TypedResponse, TypedRows};
pub use rows::{Fields, Response, Row, Rows};

#[cfg(not(any(
    feature = "sqlite",
    feature = "postgres-tcp",
    all(feature = "postgres", unix)
)))]
compile_error!("enable sqlite, postgres-tcp, or postgres on Unix");

/// A blocking database connection with reusable result storage.
pub trait Connection {
    /// The backend's bindable value type.
    type Parameter<'a>: ?Sized + 'a;

    /// The backend's explicit parameter type.
    type ParameterType;

    /// A prepared statement borrowing the connection and any declared parameter types.
    type Statement<'conn, 'schema>: for<'a> Statement<Parameter<'a> = Self::Parameter<'a>>
    where
        Self: 'conn;

    /// Execute one SQL statement. Choose each field's Rust type when decoding it.
    ///
    /// ```compile_fail,E0499
    /// use rowframe::Connection;
    ///
    /// fn overwrite(connection: &mut impl Connection) {
    ///     let first = connection.query("SELECT 1", &[]).unwrap();
    ///     let _second = connection.query("SELECT 2", &[]).unwrap();
    ///     assert_eq!(first.rows().count(), 1);
    /// }
    /// ```
    fn query<'a>(
        &mut self,
        sql: &str,
        params: &[&Self::Parameter<'a>],
    ) -> Result<Response<'_>, Error>;

    /// Execute a query and decode exactly one row with one column into a copyable value.
    fn query_scalar<'a, T: Copy + for<'row> FromSql<'row>>(
        &mut self,
        sql: &str,
        params: &[&Self::Parameter<'a>],
    ) -> Result<T, Error> {
        projection::scalar(self.query(sql, params)?.rows())
    }

    /// Decode one column from at most one row. The outer option represents
    /// row presence. Choose an optional value type to decode SQL NULL.
    fn query_scalar_optional<'a, T: Copy + for<'row> FromSql<'row>>(
        &mut self,
        sql: &str,
        params: &[&Self::Parameter<'a>],
    ) -> Result<Option<T>, Error> {
        projection::optional_scalar(self.query(sql, params)?.rows())
    }

    /// Prepare a statement for repeated execution on this connection.
    ///
    /// PostgreSQL infers parameter types from the SQL. SQLite uses the types
    /// of the bound values. The statement borrows the connection until dropped.
    /// PostgreSQL binary parameters must match the inferred SQL types.
    fn prepare(&mut self, sql: &str) -> Result<Self::Statement<'_, 'static>, Error>;

    /// Prepare a statement with explicit parameter types.
    fn prepare_typed<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [Self::ParameterType],
    ) -> Result<Self::Statement<'conn, 'schema>, Error>;
}

/// A blocking prepared statement that reuses its connection's result storage.
pub trait Statement {
    /// The backend's bindable value type.
    type Parameter<'a>: ?Sized + 'a;

    /// Execute with a fresh value for each parameter.
    fn query<'a>(&mut self, params: &[&Self::Parameter<'a>]) -> Result<Response<'_>, Error>;

    /// Decode exactly one result row with one column into a copyable value.
    fn query_scalar<'a, T: Copy + for<'row> FromSql<'row>>(
        &mut self,
        params: &[&Self::Parameter<'a>],
    ) -> Result<T, Error> {
        projection::scalar(self.query(params)?.rows())
    }

    /// Decode one column from at most one row. The outer option represents
    /// row presence. Choose an optional value type to decode SQL NULL.
    fn query_scalar_optional<'a, T: Copy + for<'row> FromSql<'row>>(
        &mut self,
        params: &[&Self::Parameter<'a>],
    ) -> Result<Option<T>, Error> {
        projection::optional_scalar(self.query(params)?.rows())
    }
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
