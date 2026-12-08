use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::Stream;
use tokio::sync::mpsc;

use crate::Error;

use super::{
    AsyncSqliteConnection, AsyncSqlitePool, AsyncSqlitePoolConnection, AsyncSqliteTransaction,
    FromNamedRow, FromSqlite, SqliteRow, SqliteValue, Value,
};

pub use super::AsyncSqliteExecution as QueryResult;

/// The database type used by SQLite query builders.
pub struct Sqlite;

/// Encode a parameter as an owned SQLite storage value.
pub trait EncodeSqlite {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error>;

    /// Encode a value that can be moved into the query if it already owns its storage.
    fn into_sqlite(self) -> Result<SqliteValue, Error>
    where
        Self: Sized,
    {
        self.encode_sqlite()
    }
}

impl<T: EncodeSqlite + ?Sized> EncodeSqlite for &T {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        T::encode_sqlite(self)
    }
}

impl<T: EncodeSqlite> EncodeSqlite for Option<T> {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        self.as_ref()
            .map_or(Ok(SqliteValue::Null), EncodeSqlite::encode_sqlite)
    }

    fn into_sqlite(self) -> Result<SqliteValue, Error> {
        self.map_or(Ok(SqliteValue::Null), EncodeSqlite::into_sqlite)
    }
}

impl EncodeSqlite for SqliteValue {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        Ok(self.clone())
    }

    fn into_sqlite(self) -> Result<SqliteValue, Error> {
        Ok(self)
    }
}

impl EncodeSqlite for Value<'_> {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        Ok((*self).into())
    }
}

macro_rules! scalar_encode {
    ($($ty:ty => $variant:ident);+ $(;)?) => {
        $(
            impl EncodeSqlite for $ty {
                fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
                    Ok(SqliteValue::$variant((*self).into()))
                }
            }
        )+
    };
}

scalar_encode! {
    bool => Integer;
    i8 => Integer;
    i16 => Integer;
    i32 => Integer;
    i64 => Integer;
    u8 => Integer;
    u16 => Integer;
    u32 => Integer;
    f32 => Real;
    f64 => Real;
}

macro_rules! checked_integer_encode {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl EncodeSqlite for $ty {
                fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
                    i64::try_from(*self)
                        .map(SqliteValue::Integer)
                        .map_err(|_| Error::InvalidInput("parameter exceeds the SQLite INTEGER range"))
                }
            }
        )+
    };
}

checked_integer_encode!(u64, usize, isize);

impl EncodeSqlite for str {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        Ok(SqliteValue::Text(self.to_owned()))
    }
}

impl EncodeSqlite for String {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        self.as_str().encode_sqlite()
    }

    fn into_sqlite(self) -> Result<SqliteValue, Error> {
        Ok(SqliteValue::Text(self))
    }
}

impl EncodeSqlite for [u8] {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        Ok(SqliteValue::Blob(self.to_vec()))
    }
}

impl<const N: usize> EncodeSqlite for [u8; N] {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        self.as_slice().encode_sqlite()
    }
}

impl EncodeSqlite for Vec<u8> {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        self.as_slice().encode_sqlite()
    }

    fn into_sqlite(self) -> Result<SqliteValue, Error> {
        Ok(SqliteValue::Blob(self))
    }
}

#[cfg(feature = "uuid")]
impl EncodeSqlite for uuid::Uuid {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        self.as_bytes().encode_sqlite()
    }
}

#[cfg(feature = "json")]
impl EncodeSqlite for serde_json::Value {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        Ok(SqliteValue::Text(self.to_string()))
    }
}

#[cfg(all(feature = "json", feature = "serde"))]
impl<T: serde::Serialize> EncodeSqlite for super::Json<T> {
    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
        serde_json::to_string(&self.0)
            .map(SqliteValue::Text)
            .map_err(|_| Error::InvalidInput("could not encode SQLite JSON parameter"))
    }
}

#[cfg(feature = "chrono")]
mod datetime {
    use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat, TimeZone};

    use super::{EncodeSqlite, Error, SqliteValue};

    impl<Tz: TimeZone> EncodeSqlite for DateTime<Tz>
    where
        Tz::Offset: std::fmt::Display,
    {
        fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
            Ok(SqliteValue::Text(
                self.to_rfc3339_opts(SecondsFormat::AutoSi, false),
            ))
        }
    }

    macro_rules! naive_encode {
        ($($ty:ty => $format:literal);+ $(;)?) => {
            $(
                impl EncodeSqlite for $ty {
                    fn encode_sqlite(&self) -> Result<SqliteValue, Error> {
                        Ok(SqliteValue::Text(self.format($format).to_string()))
                    }
                }
            )+
        };
    }

    naive_encode! {
        NaiveDate => "%F";
        NaiveDateTime => "%F %T%.f";
        NaiveTime => "%T%.f";
    }
}

/// A single SQLite statement with owned parameters and a result decoder.
#[must_use]
pub struct Query<'q, DB = Sqlite, T = SqliteRow> {
    sql: &'q str,
    params: Result<Vec<SqliteValue>, Error>,
    decode: fn(SqliteRow) -> Result<T, Error>,
    database: PhantomData<fn() -> DB>,
}

/// A statement projecting each row to a Rust type.
pub type QueryAs<'q, DB, T> = Query<'q, DB, T>;

/// A statement decoding the first column of each row.
pub type QueryScalar<'q, DB, T> = Query<'q, DB, T>;

/// Construct a statement that returns owned SQLite rows.
pub fn query(sql: &str) -> Query<'_> {
    Query::new(sql, Ok)
}

/// Construct a statement that projects each row using its `FromNamedRow` implementation.
pub fn query_as<DB, T: for<'row> FromNamedRow<'row>>(sql: &str) -> QueryAs<'_, DB, T> {
    Query::new(sql, |row| T::from_row(&row))
}

/// Construct a statement that decodes the first column of each row.
pub fn query_scalar<DB, T: for<'row> FromSqlite<'row>>(sql: &str) -> QueryScalar<'_, DB, T> {
    Query::new(sql, |row| row.try_get(0))
}

impl<'q, DB, T> Query<'q, DB, T> {
    fn new(sql: &'q str, decode: fn(SqliteRow) -> Result<T, Error>) -> Self {
        Self {
            sql,
            params: Ok(Vec::new()),
            decode,
            database: PhantomData,
        }
    }
}

impl<T> Query<'_, Sqlite, T> {
    /// Append a parameter. Encoding failures are returned when the query runs.
    pub fn bind(mut self, value: impl EncodeSqlite) -> Self {
        self.params = self.params.and_then(|mut params| {
            params.push(value.into_sqlite()?);
            Ok(params)
        });
        self
    }

    /// Execute a statement and discard any returned rows.
    pub async fn execute<'e>(
        self,
        executor: impl SqliteExecutor<'e>,
    ) -> Result<QueryResult, Error> {
        let params = self.params?;
        executor
            .into_source()
            .acquire()
            .await?
            .connection()
            .execute_owned(self.sql.to_owned(), params)
            .await
    }

    /// Return the first result row or `Error::NoRows`.
    pub async fn fetch_one<'e>(self, executor: impl SqliteExecutor<'e>) -> Result<T, Error> {
        self.fetch_optional(executor).await?.ok_or(Error::NoRows)
    }

    /// Return the first result row, if any.
    pub async fn fetch_optional<'e>(
        self,
        executor: impl SqliteExecutor<'e>,
    ) -> Result<Option<T>, Error> {
        let params = self.params?;
        executor
            .into_source()
            .acquire()
            .await?
            .connection()
            .fetch_owned(self.sql.to_owned(), params, true)
            .await?
            .pop()
            .map(self.decode)
            .transpose()
    }

    /// Return every result row.
    pub async fn fetch_all<'e>(self, executor: impl SqliteExecutor<'e>) -> Result<Vec<T>, Error> {
        let params = self.params?;
        let rows = executor
            .into_source()
            .acquire()
            .await?
            .connection()
            .fetch_owned(self.sql.to_owned(), params, false)
            .await?;
        rows.into_iter().map(self.decode).collect()
    }

    /// Stream results through a bounded buffer, holding the connection until completion or drop.
    pub fn fetch<'e>(
        self,
        executor: impl SqliteExecutor<'e>,
    ) -> Pin<Box<dyn Stream<Item = Result<T, Error>> + Send + 'e>>
    where
        T: 'e,
    {
        let sql = self.sql.to_owned();
        let params = self.params;
        let source = executor.into_source();
        let start = async move {
            let params = params?;
            let mut lease = source.acquire().await?;
            let rows = lease.connection().stream_owned(sql, params).await?;
            Ok(RowCursor {
                rows,
                _lease: lease,
            })
        };
        Box::pin(Fetch {
            opening: Some(Box::pin(start)),
            cursor: None,
            decode: self.decode,
        })
    }
}

/// A sequence of one or more SQLite statements without bound parameters.
#[must_use]
pub struct RawSql<'q>(&'q str);

/// Construct a batch of SQL statements. Use a transaction if the batch must be atomic.
pub fn raw_sql(sql: &str) -> RawSql<'_> {
    RawSql(sql)
}

impl RawSql<'_> {
    /// Execute the batch and discard any returned rows.
    pub async fn execute<'e>(
        self,
        executor: impl SqliteExecutor<'e>,
    ) -> Result<QueryResult, Error> {
        executor
            .into_source()
            .acquire()
            .await?
            .connection()
            .batch_execute_owned(self.0.to_owned())
            .await
    }
}

/// A connection, transaction, or pool that can run an asynchronous SQLite query.
pub trait SqliteExecutor<'e>: executor::IntoSource<'e> + Send + 'e {}

impl<'e, E: executor::IntoSource<'e> + Send + 'e> SqliteExecutor<'e> for E {}

mod executor {
    use super::*;

    pub trait IntoSource<'e> {
        fn into_source(self) -> Source<'e>;
    }

    pub enum Source<'e> {
        Connection(&'e mut AsyncSqliteConnection),
        Pool(&'e AsyncSqlitePool),
    }

    impl<'e> Source<'e> {
        pub(super) async fn acquire(self) -> Result<Lease<'e>, Error> {
            match self {
                Self::Connection(connection) => Ok(Lease::Borrowed(connection)),
                Self::Pool(pool) => pool.acquire().await.map(Lease::Pooled),
            }
        }
    }

    pub enum Lease<'e> {
        Borrowed(&'e mut AsyncSqliteConnection),
        Pooled(AsyncSqlitePoolConnection),
    }

    impl Lease<'_> {
        pub(super) fn connection(&mut self) -> &mut AsyncSqliteConnection {
            match self {
                Self::Borrowed(connection) => connection,
                Self::Pooled(connection) => connection,
            }
        }
    }

    impl<'e> IntoSource<'e> for &'e mut AsyncSqliteConnection {
        fn into_source(self) -> Source<'e> {
            Source::Connection(self)
        }
    }

    impl<'e> IntoSource<'e> for &'e mut AsyncSqlitePoolConnection {
        fn into_source(self) -> Source<'e> {
            Source::Connection(self)
        }
    }

    impl<'e> IntoSource<'e> for &'e mut AsyncSqliteTransaction<'_> {
        fn into_source(self) -> Source<'e> {
            Source::Connection(self)
        }
    }

    impl<'e> IntoSource<'e> for &'e AsyncSqlitePool {
        fn into_source(self) -> Source<'e> {
            Source::Pool(self)
        }
    }
}

struct RowCursor<'e> {
    rows: mpsc::Receiver<Result<SqliteRow, Error>>,
    _lease: executor::Lease<'e>,
}

type OpenCursor<'e> = Pin<Box<dyn Future<Output = Result<RowCursor<'e>, Error>> + Send + 'e>>;

struct Fetch<'e, T> {
    opening: Option<OpenCursor<'e>>,
    cursor: Option<RowCursor<'e>>,
    decode: fn(SqliteRow) -> Result<T, Error>,
}

impl<T> Stream for Fetch<'_, T> {
    type Item = Result<T, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let stream = self.get_mut();
        if let Some(opening) = &mut stream.opening {
            let ready = std::task::ready!(opening.as_mut().poll(cx));
            stream.opening = None;
            match ready {
                Ok(cursor) => stream.cursor = Some(cursor),
                Err(error) => return Poll::Ready(Some(Err(error))),
            }
        }

        let Some(cursor) = &mut stream.cursor else {
            return Poll::Ready(None);
        };
        let row = std::task::ready!(cursor.rows.poll_recv(cx));
        if row.is_none() {
            stream.cursor = None;
        }
        Poll::Ready(row.map(|result| result.and_then(stream.decode)))
    }
}
