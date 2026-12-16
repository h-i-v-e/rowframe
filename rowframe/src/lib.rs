//! Read PostgreSQL rows directly from reusable buffers.
//!
//! Use [`postgres::PostgresConnection`] and the [`Connection`] trait for
//! blocking I/O. With `postgres-async`, the Tokio clients expose async
//! methods directly. Bind values as parameters using [`postgres::ToSql`].
//! Choose a Rust type at each read with [`Fields::decode_next`], or define
//! a [`FromRow`] projection to decode rows on demand.
//!
//! # Read a borrowed field
//!
//! ```no_run
//! use rowframe::{Connection, Error, postgres::PostgresConnection};
//!
//! fn print_labels(db: &mut PostgresConnection<'_>, after: i64) -> Result<(), Error> {
//!     let response = db.query(
//!         "SELECT id, label FROM item WHERE id > $1 ORDER BY id", &[&after],
//!     )?;
//!     for row in response.rows() {
//!         row.require_field_count(2)?;
//!         let mut fields = row.fields();
//!         let id: i64 = fields.decode_next()?;
//!         let label: Option<&str> = fields.decode_next()?;
//!         println!("{id} {}", label.unwrap_or("(unlabelled)"));
//!     }
//!     Ok(())
//! }
//! ```
//!
//! Here `label` borrows the bytes of the response. Choose `Option<String>`
//! when the value must survive the next query. Wrap a type in `Option` to
//! accept SQL NULL. An empty string still decodes as `Some("")`.
//!
//! # Choose how long to keep results
//!
//! | Need | API | Storage |
//! | --- | --- | --- |
//! | Read rows before the next query | [`Response::rows`] | Borrows the receive buffer |
//! | Decode a projection lazily | [`RowSource::into_typed`] | Retains the response and runs [`FromRow`] per row |
//! | Enforce zero or one row | [`TypedResponse::into_single_row`] | Keeps the bytes alive for [`SingleRow::project`] |
//! | Keep a result while reusing an async connection | `PooledResponseRef::take_buffer` | Transfers the receive buffer to the result |
//! | Limit rows received at once | Async `query_batches` | Reuses a buffer between batches |
//!
//! The regular query methods buffer a complete result before returning.
//! Lazy decoding saves work on unread fields. For a large export, use batches
//! to limit how many rows arrive together. Individual rows can still be large.
//!
//! # Cargo features
//!
//! | Feature | Enables |
//! | --- | --- |
//! | `postgres-tcp` (default) | Blocking TCP and password authentication |
//! | `postgres-async` | Tokio connections, transactions, listeners and batched reads |
//! | `postgres-tls`, `postgres-async-tls` | Verified TLS for blocking or async TCP |
//! | `postgres-config` | Parse connection URLs and select a transport |
//! | `postgres-buffer-pool` (default) | Cache detached buffers on async pooled connections |
//! | `postgres-deadpool` | Recycle physical connections with Deadpool |
//! | `uuid`, `chrono`, `decimal`, `json` | Additional Rust types in [`codec`] |
//! | `postgres-array`, `postgres-interval` | Binary arrays and calendar intervals |
//! | `postgres-postgis`, `postgres-postgis-raster`, `postgres-postgis-topology` | Spatial codecs |
//! | `serde` | Serialize typed results and supported codec values |
//!
//! On Unix, `default-features = false` keeps the socket client with peer or
//! trust authentication and no external dependencies. Other platforms need
//! `postgres-tcp` or a feature that includes it. The `postgres` feature is
//! retained for existing manifests.
//!
//! # License
//!
//! Rowframe is licensed under [Zero-Clause BSD (0BSD)](https://opensource.org/license/0bsd).

mod error;
mod field;
mod projection;
mod rows;

pub mod codec;
#[cfg(any(unix, feature = "postgres-tcp"))]
pub mod postgres;

pub use error::Error;
pub use field::{Field, FieldFormat, FromSql};
pub use projection::{FromRow, RowSource, SingleRow, TypedResponse, TypedRows};
pub use rows::{Fields, Response, Row, Rows};

#[cfg(not(any(unix, feature = "postgres-tcp")))]
compile_error!("enable postgres-tcp on platforms without Unix sockets");

/// A blocking database connection with reusable result storage.
///
/// Import this trait to call [`query`](Self::query) or [`prepare`](Self::prepare)
/// on a [`postgres::PostgresConnection`]. Keep a prepared [`Statement`] while
/// executing the same SQL with new values. Its exclusive borrow prevents
/// another operation from invalidating the prepared state.
pub trait Connection {
    /// The bindable value type.
    type Parameter<'a>: ?Sized + 'a;

    /// The explicit parameter type.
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

    /// Execute a query and decode exactly one row with one column into an owned value.
    ///
    /// The result can outlive the response buffer. Use `String` for text or
    /// `Vec<u8>` for bytes. To borrow field data instead, use [`Self::query`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoRows`] or [`Error::TooManyRows`] on a cardinality
    /// mismatch and [`Error::ColumnCount`] for an unexpected row width.
    /// Query and field decoding errors propagate to the caller.
    fn query_scalar<'a, T: for<'row> FromSql<'row>>(
        &mut self,
        sql: &str,
        params: &[&Self::Parameter<'a>],
    ) -> Result<T, Error> {
        projection::scalar(self.query(sql, params)?.rows())
    }

    /// Decode one column from at most one row. The outer option represents
    /// row presence. Choose an optional value type to decode SQL NULL.
    ///
    /// For `Option<Option<i64>>`, `None` means no row, `Some(None)` means
    /// one SQL NULL, and `Some(Some(n))` means one integer.
    ///
    /// # Errors
    ///
    /// Multiple rows produce [`Error::TooManyRows`]. The single row must
    /// contain exactly one column decodable as `T`.
    fn query_scalar_optional<'a, T: for<'row> FromSql<'row>>(
        &mut self,
        sql: &str,
        params: &[&Self::Parameter<'a>],
    ) -> Result<Option<T>, Error> {
        projection::optional_scalar(self.query(sql, params)?.rows())
    }

    /// Prepare a statement for repeated execution on this connection.
    ///
    /// PostgreSQL infers parameter types from the SQL. Binary parameters must
    /// match those types. The statement borrows the connection until dropped.
    fn prepare(&mut self, sql: &str) -> Result<Self::Statement<'_, 'static>, Error>;

    /// Prepare a statement with explicit parameter types.
    ///
    /// The type slice is borrowed for the life of the statement. Each value
    /// is encoded against its corresponding declaration on every execution.
    /// Use [`postgres::ParamType::Infer`] for slots PostgreSQL should infer.
    fn prepare_typed<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [Self::ParameterType],
    ) -> Result<Self::Statement<'conn, 'schema>, Error>;
}

/// A blocking prepared statement that reuses its connection's result storage.
pub trait Statement {
    /// The bindable value type.
    type Parameter<'a>: ?Sized + 'a;

    /// Execute with a fresh value for each parameter.
    fn query<'a>(&mut self, params: &[&Self::Parameter<'a>]) -> Result<Response<'_>, Error>;

    /// Decode exactly one result row with one column into an owned value.
    fn query_scalar<'a, T: for<'row> FromSql<'row>>(
        &mut self,
        params: &[&Self::Parameter<'a>],
    ) -> Result<T, Error> {
        projection::scalar(self.query(params)?.rows())
    }

    /// Decode one column from at most one row. The outer option represents
    /// row presence. Choose an optional value type to decode SQL NULL.
    fn query_scalar_optional<'a, T: for<'row> FromSql<'row>>(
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
