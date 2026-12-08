//! SQLite connections and native result encoding.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::slice;
#[cfg(feature = "sqlite-async")]
use std::sync::Arc;

use crate::{Connection, Error, FieldFormat, Response, Statement, validate_sql};

mod param;
pub use param::{ToSql, Value, ValueType};
mod hooks;
use hooks::Hooks;
pub use hooks::{SqliteOperation, UpdateHookResult};
#[cfg(feature = "sqlite-async")]
mod dynamic_row;
#[cfg(all(feature = "sqlite-async", feature = "json", feature = "serde"))]
pub use dynamic_row::Json;
#[cfg(feature = "sqlite-async")]
pub use dynamic_row::{ColumnIndex, FromNamedRow, FromSqlite, Row, SqliteRow, SqliteValue};
#[cfg(feature = "sqlite-async")]
mod asynchronous;
#[cfg(feature = "sqlite-async")]
mod pool;
#[cfg(feature = "sqlite-async")]
mod query;
#[cfg(feature = "sqlite-async")]
pub use asynchronous::{
    AsyncSqliteConnection, AsyncSqliteExecution, AsyncSqliteResponse, AsyncSqliteTransaction,
};
#[cfg(feature = "sqlite-async")]
pub use pool::{AsyncSqlitePool, AsyncSqlitePoolConnection};
#[cfg(feature = "sqlite-async")]
pub use query::{
    EncodeSqlite, Query, QueryAs, QueryResult, QueryScalar, RawSql, Sqlite, SqliteExecutor, query,
    query_as, query_scalar, raw_sql,
};

/// A SQLite bind or execution error.
#[derive(Debug)]
#[non_exhaustive]
pub enum SqliteError {
    /// A result code returned by SQLite.
    Code { code: i32 },
    /// An extended result code and its diagnostic from SQLite.
    Database { code: i32, message: String },
    /// A bound value conflicts with the declared storage class.
    ParameterType {
        parameter: usize,
        expected: ValueType,
        actual: ValueType,
    },
    /// A named column is absent from the result.
    ColumnNotFound { name: String },
    /// A zero-based column index is outside the result.
    ColumnIndexOutOfBounds { index: usize, len: usize },
}

impl SqliteError {
    /// The SQLite result code, including any extended result bits.
    pub fn extended_code(&self) -> Option<i32> {
        match self {
            Self::Code { code } | Self::Database { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// The primary SQLite result code.
    pub fn primary_code(&self) -> Option<i32> {
        self.extended_code().map(|code| code & 0xff)
    }

    /// The diagnostic reported by the database, when available.
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::Database { message, .. } => Some(message),
            _ => None,
        }
    }

    /// Whether a unique constraint, primary key, or row ID was duplicated.
    pub fn is_unique_violation(&self) -> bool {
        matches!(
            self.extended_code(),
            Some(SQLITE_CONSTRAINT_PRIMARYKEY | SQLITE_CONSTRAINT_UNIQUE | SQLITE_CONSTRAINT_ROWID)
        )
    }

    /// Whether a foreign-key constraint failed.
    pub fn is_foreign_key_violation(&self) -> bool {
        self.extended_code() == Some(SQLITE_CONSTRAINT_FOREIGNKEY)
    }

    /// Whether a `NOT NULL` constraint failed.
    pub fn is_not_null_violation(&self) -> bool {
        self.extended_code() == Some(SQLITE_CONSTRAINT_NOTNULL)
    }

    /// Whether a `CHECK` constraint failed.
    pub fn is_check_violation(&self) -> bool {
        self.extended_code() == Some(SQLITE_CONSTRAINT_CHECK)
    }
}

impl fmt::Display for SqliteError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code { code } => write!(out, "SQLite error {code}"),
            Self::Database { code, message } => write!(out, "SQLite error {code}: {message}"),
            Self::ColumnNotFound { name } => write!(out, "SQLite column {name:?} not found"),
            Self::ColumnIndexOutOfBounds { index, len } => {
                write!(out, "SQLite column index {index} exceeds {len} columns")
            }
            Self::ParameterType {
                parameter,
                expected,
                actual,
            } => {
                write!(
                    out,
                    "expected parameter {parameter} to be {expected:?}, got {actual:?}"
                )
            }
        }
    }
}

impl std::error::Error for SqliteError {}

impl From<SqliteError> for Error {
    fn from(error: SqliteError) -> Self {
        Self::Sqlite(error)
    }
}

/// A SQLite connection with a caller-owned result buffer.
///
/// Result values are copied in the representation of their SQLite storage class.
///
/// ```compile_fail,E0599
/// use rowframe::FieldFormat;
/// use rowframe::sqlite::SqliteConnection;
///
/// fn raw_query(connection: &mut SqliteConnection<'_>) {
///     let _ = connection.query_raw("SELECT 1", &[], FieldFormat::Binary);
/// }
/// ```
#[must_use]
pub struct SqliteConnection<'buffer> {
    database: Database,
    buffer: &'buffer mut Vec<u8>,
}

impl<'buffer> SqliteConnection<'buffer> {
    /// Open or create a SQLite database. Use `:memory:` for an in-memory database.
    pub fn open(path: impl AsRef<Path>, buffer: &'buffer mut Vec<u8>) -> Result<Self, Error> {
        let database = Database::open(path.as_ref())?;
        Ok(Self { database, buffer })
    }

    /// Execute a statement without result columns and return its direct change count.
    pub fn execute(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<u64, Error> {
        validate_sql(sql)?;
        let mut statement = self.database.compile(sql)?;
        if statement.field_count()? != 0 {
            return Err(Error::InvalidInput("SQLite command has result columns"));
        }
        statement.execute_command(params, BindMode::Positional(None))
    }

    /// Execute a SQL script in order, discarding result rows.
    ///
    /// Statements before an error retain their effects according to SQLite's
    /// transaction state. Include explicit transaction SQL for atomic batches.
    pub fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        self.batch_execute_count(sql).map(|_| ())
    }

    pub(super) fn batch_execute_count(&mut self, mut sql: &str) -> Result<u64, Error> {
        if sql.as_bytes().contains(&0) {
            return Err(Error::InvalidInput("SQL contains NUL"));
        }
        let mut changes = 0_u64;
        while !sql.is_empty() {
            let (statement, tail) = self.database.compile_next(sql)?;
            if tail.len() >= sql.len() {
                return Err(Error::Protocol("SQLite did not consume any SQL"));
            }
            if let Some(mut statement) = statement {
                changes = changes
                    .checked_add(statement.execute_command(&[], BindMode::Unbound)?)
                    .ok_or(Error::Protocol("SQLite batch change count overflow"))?;
            }
            sql = tail;
        }
        Ok(changes)
    }

    /// Whether the connection is currently outside an explicit transaction.
    pub fn is_autocommit(&self) -> bool {
        // SAFETY: the connection is live and exclusively owned.
        unsafe { sqlite3_get_autocommit(self.database.handle.as_ptr()) != 0 }
    }

    /// The row ID of the last successful insert on this connection.
    pub fn last_insert_rowid(&self) -> i64 {
        // SAFETY: the connection is live and exclusively owned.
        unsafe { sqlite3_last_insert_rowid(self.database.handle.as_ptr()) }
    }

    #[cfg(feature = "sqlite-async")]
    pub(super) fn execute_discard(
        &mut self,
        sql: &str,
        params: &[&dyn ToSql],
    ) -> Result<u64, Error> {
        validate_sql(sql)?;
        self.database
            .compile(sql)?
            .execute_command(params, BindMode::Numbered)
    }

    #[cfg(feature = "sqlite-async")]
    pub(super) fn take_response_buffer(&mut self) -> Vec<u8> {
        std::mem::take(self.buffer)
    }

    fn prepare_statement<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: Option<&'schema [ValueType]>,
    ) -> Result<SqliteStatement<'conn, 'schema>, Error> {
        validate_sql(sql)?;
        let compiled = self.database.compile(sql)?;
        if let Some(types) = parameter_types {
            compiled.check_parameter_count(types.len())?;
        }
        Ok(SqliteStatement {
            compiled,
            buffer: self.buffer,
            parameter_types,
        })
    }
}

impl Connection for SqliteConnection<'_> {
    type Parameter<'a> = dyn ToSql + 'a;
    type ParameterType = ValueType;

    type Statement<'conn, 'schema>
        = SqliteStatement<'conn, 'schema>
    where
        Self: 'conn;

    fn query(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<Response<'_>, Error> {
        validate_sql(sql)?;
        let range =
            self.database
                .compile(sql)?
                .execute(self.buffer, params, BindMode::Positional(None))?;
        Ok(Response::new(
            &self.buffer[range],
            FieldFormat::Binary.into(),
        ))
    }

    fn prepare(&mut self, sql: &str) -> Result<SqliteStatement<'_, 'static>, Error> {
        self.prepare_statement(sql, None)
    }

    fn prepare_typed<'conn, 'schema>(
        &'conn mut self,
        sql: &str,
        parameter_types: &'schema [ValueType],
    ) -> Result<SqliteStatement<'conn, 'schema>, Error> {
        self.prepare_statement(sql, Some(parameter_types))
    }
}

/// A prepared statement that borrows a SQLite connection.
#[must_use]
pub struct SqliteStatement<'conn, 'schema> {
    compiled: CompiledStatement<'conn>,
    buffer: &'conn mut Vec<u8>,
    parameter_types: Option<&'schema [ValueType]>,
}

impl SqliteStatement<'_, '_> {
    /// The number of result columns, including when the query returns no rows.
    pub fn column_count(&self) -> Result<usize, Error> {
        self.compiled.field_count().map(usize::from)
    }

    /// The name of a zero-based result column, including an explicit alias.
    ///
    /// SQLite may recompile the statement at execution and change its metadata.
    pub fn column_name(&self, column: usize) -> Option<String> {
        self.compiled.column_name(column.try_into().ok()?)
    }

    #[cfg(feature = "sqlite-async")]
    pub(super) fn query_numbered(&mut self, params: &[&dyn ToSql]) -> Result<Response<'_>, Error> {
        self.query_in_mode(params, BindMode::Numbered)
    }

    #[cfg(feature = "sqlite-async")]
    pub(super) fn query_owned(
        &mut self,
        params: &[&dyn ToSql],
        first_only: bool,
    ) -> Result<Vec<SqliteRow>, Error> {
        let mut rows = Vec::new();
        self.stream_owned(params, |row| {
            rows.push(row);
            !first_only
        })?;
        Ok(rows)
    }

    #[cfg(feature = "sqlite-async")]
    pub(super) fn stream_owned(
        &mut self,
        params: &[&dyn ToSql],
        mut send: impl FnMut(SqliteRow) -> bool,
    ) -> Result<(), Error> {
        self.compiled
            .run(params, BindMode::Numbered, Output::Owned(&mut send))
    }

    fn query_in_mode(
        &mut self,
        params: &[&dyn ToSql],
        mode: BindMode<'_>,
    ) -> Result<Response<'_>, Error> {
        let range = self.compiled.execute(self.buffer, params, mode)?;
        Ok(Response::new(
            &self.buffer[range],
            FieldFormat::Binary.into(),
        ))
    }
}

impl Statement for SqliteStatement<'_, '_> {
    type Parameter<'a> = dyn ToSql + 'a;

    fn query(&mut self, params: &[&dyn ToSql]) -> Result<Response<'_>, Error> {
        self.query_in_mode(params, BindMode::Positional(self.parameter_types))
    }
}

const SQLITE_OK: c_int = 0;
const SQLITE_NOMEM: c_int = 7;
const SQLITE_CONSTRAINT: c_int = 19;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;

const SQLITE_CONSTRAINT_CHECK: c_int = SQLITE_CONSTRAINT | (1 << 8);
const SQLITE_CONSTRAINT_FOREIGNKEY: c_int = SQLITE_CONSTRAINT | (3 << 8);
const SQLITE_CONSTRAINT_NOTNULL: c_int = SQLITE_CONSTRAINT | (5 << 8);
const SQLITE_CONSTRAINT_PRIMARYKEY: c_int = SQLITE_CONSTRAINT | (6 << 8);
const SQLITE_CONSTRAINT_UNIQUE: c_int = SQLITE_CONSTRAINT | (8 << 8);
const SQLITE_CONSTRAINT_ROWID: c_int = SQLITE_CONSTRAINT | (10 << 8);

const SQLITE_INTEGER: c_int = 1;
const SQLITE_FLOAT: c_int = 2;
const SQLITE_TEXT: c_int = 3;
const SQLITE_BLOB: c_int = 4;
const SQLITE_NULL: c_int = 5;

#[repr(C)]
struct ConnectionHandle {
    _private: [u8; 0],
}

#[repr(C)]
struct StatementHandle {
    _private: [u8; 0],
}

type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_open(filename: *const c_char, db: *mut *mut ConnectionHandle) -> c_int;
    fn sqlite3_close_v2(db: *mut ConnectionHandle) -> c_int;
    fn sqlite3_errcode(db: *mut ConnectionHandle) -> c_int;
    fn sqlite3_extended_errcode(db: *mut ConnectionHandle) -> c_int;
    fn sqlite3_errmsg(db: *mut ConnectionHandle) -> *const c_char;
    fn sqlite3_changes64(db: *mut ConnectionHandle) -> i64;
    fn sqlite3_total_changes64(db: *mut ConnectionHandle) -> i64;
    fn sqlite3_get_autocommit(db: *mut ConnectionHandle) -> c_int;
    fn sqlite3_last_insert_rowid(db: *mut ConnectionHandle) -> i64;
    fn sqlite3_prepare_v2(
        db: *mut ConnectionHandle,
        sql: *const c_char,
        len: c_int,
        stmt: *mut *mut StatementHandle,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(stmt: *mut StatementHandle) -> c_int;
    fn sqlite3_reset(stmt: *mut StatementHandle) -> c_int;
    fn sqlite3_clear_bindings(stmt: *mut StatementHandle) -> c_int;
    fn sqlite3_bind_parameter_count(stmt: *mut StatementHandle) -> c_int;
    #[cfg(feature = "sqlite-async")]
    fn sqlite3_bind_parameter_name(stmt: *mut StatementHandle, index: c_int) -> *const c_char;
    fn sqlite3_bind_null(stmt: *mut StatementHandle, index: c_int) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut StatementHandle, index: c_int, value: i64) -> c_int;
    fn sqlite3_bind_double(stmt: *mut StatementHandle, index: c_int, value: f64) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut StatementHandle,
        index: c_int,
        value: *const c_char,
        len: c_int,
        destructor: Destructor,
    ) -> c_int;
    fn sqlite3_bind_blob(
        stmt: *mut StatementHandle,
        index: c_int,
        value: *const c_void,
        len: c_int,
        destructor: Destructor,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut StatementHandle) -> c_int;
    #[cfg(feature = "sqlite-async")]
    fn sqlite3_stmt_readonly(stmt: *mut StatementHandle) -> c_int;
    fn sqlite3_column_count(stmt: *mut StatementHandle) -> c_int;
    fn sqlite3_column_name(stmt: *mut StatementHandle, index: c_int) -> *const c_char;
    fn sqlite3_column_type(stmt: *mut StatementHandle, index: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut StatementHandle, index: c_int) -> i64;
    fn sqlite3_column_double(stmt: *mut StatementHandle, index: c_int) -> f64;
    fn sqlite3_column_text(stmt: *mut StatementHandle, index: c_int) -> *const u8;
    fn sqlite3_column_blob(stmt: *mut StatementHandle, index: c_int) -> *const c_void;
    fn sqlite3_column_bytes(stmt: *mut StatementHandle, index: c_int) -> c_int;
}

struct Database {
    handle: NonNull<ConnectionHandle>,
    hooks: Hooks,
}

impl Database {
    fn open(path: &Path) -> Result<Self, Error> {
        let filename = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| Error::InvalidInput("SQLite path contains NUL"))?;
        let mut handle = ptr::null_mut();
        // SAFETY: filename is a live C string and handle is writable.
        let code = unsafe { sqlite3_open(filename.as_ptr(), &mut handle) };
        // SQLite can return a connection that must be closed even when opening fails.
        let database = NonNull::new(handle).map(|handle| Self {
            handle,
            hooks: Hooks::default(),
        });
        if code != SQLITE_OK {
            return Err(match &database {
                Some(database) => database.error(code),
                None => SqliteError::Code { code }.into(),
            });
        }
        database.ok_or(Error::Protocol("SQLite opened a null connection"))
    }

    fn compile(&mut self, sql: &str) -> Result<CompiledStatement<'_>, Error> {
        let (statement, tail) = self.compile_next(sql)?;
        if !only_sql_trivia(tail.as_bytes()) {
            return Err(Error::InvalidInput(
                "SQL must contain exactly one statement",
            ));
        }
        statement.ok_or(Error::InvalidInput(
            "SQL must contain exactly one statement",
        ))
    }

    fn compile_next<'sql>(
        &mut self,
        sql: &'sql str,
    ) -> Result<(Option<CompiledStatement<'_>>, &'sql str), Error> {
        let len = c_int::try_from(sql.len())
            .map_err(|_| Error::InvalidInput("SQL is too long for SQLite"))?;
        let mut handle = ptr::null_mut();
        let mut tail = ptr::null();
        // SAFETY: the connection is live, sql has len readable bytes, and the
        // out-pointers are writable. Passing an explicit length needs no C string.
        let code = unsafe {
            sqlite3_prepare_v2(
                self.handle.as_ptr(),
                sql.as_ptr().cast(),
                len,
                &mut handle,
                &mut tail,
            )
        };
        self.check(code)?;
        let statement = NonNull::new(handle).map(|handle| CompiledStatement {
            handle,
            database: self,
        });
        let tail = tail
            .addr()
            .checked_sub(sql.as_ptr().addr())
            .and_then(|offset| sql.get(offset..))
            .ok_or(Error::Protocol("SQLite returned an invalid SQL tail"))?;
        Ok((statement, tail))
    }

    fn check(&self, code: c_int) -> Result<(), Error> {
        if code == SQLITE_OK {
            Ok(())
        } else {
            Err(self.error(code))
        }
    }

    fn error(&self, code: c_int) -> Error {
        let db = self.handle.as_ptr();
        // SAFETY: db is live. SQLite retains the diagnostic until a later call
        // changes it, so copy it before resetting a statement or closing db.
        unsafe {
            let extended = sqlite3_extended_errcode(db);
            if extended & 0xff == code & 0xff {
                let message = sqlite3_errmsg(db);
                if !message.is_null() {
                    return SqliteError::Database {
                        code: extended,
                        message: CStr::from_ptr(message).to_string_lossy().into_owned(),
                    }
                    .into();
                }
            }
        }
        SqliteError::Code { code }.into()
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        self.hooks.unregister(self.handle);
        // SAFETY: the owned connection is closed once, after borrowing statements.
        unsafe { sqlite3_close_v2(self.handle.as_ptr()) };
    }
}

struct CompiledStatement<'db> {
    handle: NonNull<StatementHandle>,
    database: &'db mut Database,
}

enum BindMode<'schema> {
    Positional(Option<&'schema [ValueType]>),
    #[cfg(feature = "sqlite-async")]
    Numbered,
    Unbound,
}

enum Output<'output> {
    Encoded(&'output mut Vec<u8>),
    #[cfg(feature = "sqlite-async")]
    Owned(&'output mut dyn FnMut(SqliteRow) -> bool),
    Discard,
}

enum Column<'row> {
    Null,
    Integer(i64),
    Real(f64),
    Text(&'row [u8]),
    Blob(&'row [u8]),
}

impl CompiledStatement<'_> {
    fn execute(
        &mut self,
        buffer: &mut Vec<u8>,
        params: &[&dyn ToSql],
        mode: BindMode<'_>,
    ) -> Result<Range<usize>, Error> {
        buffer.clear();
        if let Err(error) = self.run(params, mode, Output::Encoded(buffer)) {
            buffer.clear();
            return Err(error);
        }
        Ok(0..buffer.len())
    }

    fn execute_command(&mut self, params: &[&dyn ToSql], mode: BindMode<'_>) -> Result<u64, Error> {
        let db = self.database.handle.as_ptr();
        // SAFETY: the compiled statement holds the live connection exclusively.
        let before = unsafe { sqlite3_total_changes64(db) };
        self.run(params, mode, Output::Discard)?;
        // SAFETY: the command finished and the statement still owns the borrow.
        let changed = unsafe {
            if sqlite3_total_changes64(db) == before {
                0
            } else {
                sqlite3_changes64(db)
            }
        };
        // SQLite leaves its direct count unchanged after DDL. The total-change
        // check above keeps a previous write from leaking into that result.
        u64::try_from(changed).map_err(|_| Error::Protocol("negative SQLite change count"))
    }

    fn run(
        &mut self,
        params: &[&dyn ToSql],
        mode: BindMode<'_>,
        output: Output<'_>,
    ) -> Result<(), Error> {
        let mut cleanup_code = SQLITE_OK;
        let result = Execution {
            statement: self,
            params,
            cleanup_code: &mut cleanup_code,
        }
        .run(mode, output);
        result.and_then(|()| self.database.check(cleanup_code))
    }

    fn check_parameter_count(&self, actual: usize) -> Result<c_int, Error> {
        // SAFETY: the statement is live for this call.
        let expected = unsafe { sqlite3_bind_parameter_count(self.handle.as_ptr()) };
        if expected as usize == actual {
            Ok(expected)
        } else {
            Err(Error::ParameterCount {
                expected: expected as usize,
                actual,
            })
        }
    }

    fn field_count(&self) -> Result<u16, Error> {
        // SAFETY: the statement is live for this call.
        let count = unsafe { sqlite3_column_count(self.handle.as_ptr()) };
        u16::try_from(count).map_err(|_| Error::Protocol("invalid SQLite column count"))
    }

    fn column_name(&self, column: c_int) -> Option<String> {
        // SAFETY: the statement is live. Out-of-range indices return NULL.
        // Copy the name before another SQLite call can invalidate the pointer.
        let name = unsafe {
            let name = sqlite3_column_name(self.handle.as_ptr(), column);
            if name.is_null() {
                return None;
            }
            CStr::from_ptr(name)
        };
        name.to_str().ok().map(str::to_owned)
    }

    #[cfg(feature = "sqlite-async")]
    fn column_names(&self, field_count: u16) -> Result<Arc<[String]>, Error> {
        (0..field_count)
            .map(|column| {
                self.column_name(c_int::from(column))
                    .ok_or(Error::Protocol("SQLite returned an invalid column name"))
            })
            .collect()
    }

    #[cfg(feature = "sqlite-async")]
    fn owned_row(&mut self, columns: &Arc<[String]>) -> Result<SqliteRow, Error> {
        let values = (0..columns.len() as c_int)
            .map(|index| {
                Ok(match self.column(index)? {
                    Column::Null => SqliteValue::Null,
                    Column::Integer(value) => SqliteValue::Integer(value),
                    Column::Real(value) => SqliteValue::Real(value),
                    Column::Text(value) => SqliteValue::Text(
                        std::str::from_utf8(value)
                            .map_err(|_| Error::DecodeField { target: "UTF-8" })?
                            .to_owned(),
                    ),
                    Column::Blob(value) => SqliteValue::Blob(value.to_vec()),
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        Ok(SqliteRow::new(Arc::clone(columns), values))
    }

    fn append_row(&mut self, buffer: &mut Vec<u8>, field_count: u16) -> Result<(), Error> {
        let row_start = buffer.len();
        buffer.try_reserve(7 + 4 * usize::from(field_count))?;
        buffer.extend_from_slice(&[b'D', 0, 0, 0, 0]);
        buffer.extend_from_slice(&field_count.to_be_bytes());
        for index in 0..field_count {
            self.append_column(buffer, c_int::from(index))?;
        }
        let len = i32::try_from(buffer.len() - row_start - 1)
            .map_err(|_| Error::Protocol("SQLite row is too large for a DataRow"))?;
        buffer[row_start + 1..row_start + 5].copy_from_slice(&len.to_be_bytes());
        Ok(())
    }

    fn append_column(&mut self, buffer: &mut Vec<u8>, index: c_int) -> Result<(), Error> {
        match self.column(index)? {
            Column::Null => append_field(buffer, None),
            Column::Integer(value) => append_field(buffer, Some(&value.to_be_bytes())),
            Column::Real(value) => append_field(buffer, Some(&value.to_be_bytes())),
            Column::Text(value) | Column::Blob(value) => append_field(buffer, Some(value)),
        }
    }

    fn column(&mut self, index: c_int) -> Result<Column<'_>, Error> {
        let stmt = self.handle.as_ptr();
        // SAFETY: sqlite3_step returned SQLITE_ROW and index is in range.
        let storage = unsafe { sqlite3_column_type(stmt, index) };
        match storage {
            SQLITE_NULL => Ok(Column::Null),
            SQLITE_INTEGER => {
                // SAFETY: this is an in-range INTEGER column on the current row.
                let value = unsafe { sqlite3_column_int64(stmt, index) };
                Ok(Column::Integer(value))
            }
            SQLITE_FLOAT => {
                // SAFETY: this is an in-range FLOAT column on the current row.
                let value = unsafe { sqlite3_column_double(stmt, index) };
                Ok(Column::Real(value))
            }
            SQLITE_TEXT => {
                // SAFETY: this is an in-range TEXT column on the current row.
                let data = unsafe { sqlite3_column_text(stmt, index) };
                self.column_bytes(index, data, false).map(Column::Text)
            }
            SQLITE_BLOB => {
                // SAFETY: this is an in-range BLOB column on the current row.
                let data = unsafe { sqlite3_column_blob(stmt, index) };
                self.column_bytes(index, data.cast(), true)
                    .map(Column::Blob)
            }
            _ => Err(Error::Protocol("invalid SQLite storage class")),
        }
    }

    fn column_bytes(
        &mut self,
        index: c_int,
        data: *const u8,
        allow_null_pointer: bool,
    ) -> Result<&[u8], Error> {
        if data.is_null() {
            // SAFETY: the connection is live. Read its error before any other
            // SQLite call can replace it.
            let code = unsafe { sqlite3_errcode(self.database.handle.as_ptr()) };
            return if code == SQLITE_NOMEM {
                Err(self.database.error(code))
            } else if allow_null_pointer {
                // SQLite returns a null pointer for an empty BLOB.
                Ok(&[])
            } else {
                Err(Error::Protocol("SQLite returned a null TEXT pointer"))
            };
        }
        // SAFETY: the index belongs to the current row. The previously called
        // text or blob accessor selected the representation used by column_bytes.
        let len = unsafe { sqlite3_column_bytes(self.handle.as_ptr(), index) } as usize;
        // SAFETY: data points to this column and is valid for len bytes. A
        // statement mutation that could invalidate it requires the same borrow.
        Ok(unsafe { slice::from_raw_parts(data, len) })
    }
}

impl Drop for CompiledStatement<'_> {
    fn drop(&mut self) {
        // SAFETY: the owned statement is finalized once while its connection lives.
        unsafe { sqlite3_finalize(self.handle.as_ptr()) };
    }
}

struct Execution<'stmt, 'db, 'params> {
    statement: &'stmt mut CompiledStatement<'db>,
    params: &'params [&'params (dyn ToSql + 'params)],
    cleanup_code: &'stmt mut c_int,
}

impl<'params> Execution<'_, '_, 'params> {
    fn run(mut self, mode: BindMode<'_>, output: Output<'_>) -> Result<(), Error> {
        match mode {
            BindMode::Positional(types) => self.bind_positional(types)?,
            #[cfg(feature = "sqlite-async")]
            BindMode::Numbered => self.bind_numbered()?,
            BindMode::Unbound => (),
        }
        let mut code = self.step();
        if code == SQLITE_ROW {
            match output {
                Output::Encoded(buffer) => {
                    // SQLite can reprepare on the first step.
                    let field_count = self.statement.field_count()?;
                    while code == SQLITE_ROW {
                        self.statement.append_row(buffer, field_count)?;
                        code = self.step();
                    }
                }
                #[cfg(feature = "sqlite-async")]
                Output::Owned(send) => return self.send_owned_rows(send),
                Output::Discard => {
                    while code == SQLITE_ROW {
                        code = self.step();
                    }
                }
            }
        }
        self.finish(code)
    }

    fn step(&mut self) -> c_int {
        // SAFETY: the statement is live, with bindings held by the guard and no
        // column data borrowed across calls.
        unsafe { sqlite3_step(self.statement.handle.as_ptr()) }
    }

    fn finish(&self, code: c_int) -> Result<(), Error> {
        match code {
            SQLITE_DONE => Ok(()),
            _ => Err(self.statement.database.error(code)),
        }
    }

    #[cfg(feature = "sqlite-async")]
    fn send_owned_rows(&mut self, send: &mut dyn FnMut(SqliteRow) -> bool) -> Result<(), Error> {
        let columns = self.statement.column_names(self.statement.field_count()?)?;
        // SAFETY: the live statement is positioned on its first row. Metadata
        // now reflects any automatic reprepare.
        let readonly = unsafe { sqlite3_stmt_readonly(self.statement.handle.as_ptr()) != 0 };
        let mut code = SQLITE_ROW;
        let mut receiving = true;
        while code == SQLITE_ROW {
            if receiving && !send(self.statement.owned_row(&columns)?) {
                if readonly {
                    return Ok(());
                }
                // RETURNING statements must finish even if nobody wants more rows.
                receiving = false;
            }
            code = self.step();
        }
        self.finish(code)
    }

    fn bind_positional(&mut self, types: Option<&[ValueType]>) -> Result<(), Error> {
        let count = self.statement.check_parameter_count(self.params.len())?;
        for (index, &param) in (1..=count).zip(self.params) {
            let value: Value<'params> = param.to_sql();
            let parameter = (index - 1) as usize;
            if let Some(types) = types {
                let expected = types[parameter];
                let actual = value.value_type();
                if expected != ValueType::Any && actual != ValueType::Null && expected != actual {
                    return Err(SqliteError::ParameterType {
                        parameter,
                        expected,
                        actual,
                    }
                    .into());
                }
            }
            self.bind_value(index, value)?;
        }
        Ok(())
    }

    #[cfg(feature = "sqlite-async")]
    fn bind_numbered(&mut self) -> Result<(), Error> {
        let stmt = self.statement.handle.as_ptr();
        // SAFETY: stmt is a live compiled statement.
        let count = unsafe { sqlite3_bind_parameter_count(stmt) };
        let mut expected = 0;
        for index in 1..=count {
            // SAFETY: stmt is live, and named parameters have a SQLite-owned C
            // string for this call. Anonymous parameters have a NULL name.
            let name = unsafe { sqlite3_bind_parameter_name(stmt, index) };
            let argument = if name.is_null() {
                index as usize
            } else {
                // SAFETY: SQLite returned a non-null NUL-terminated name above.
                let name = unsafe { CStr::from_ptr(name) };
                numbered_argument(name)?
            };
            expected = expected.max(argument);
            if let Some(param) = self.params.get(argument - 1) {
                self.bind_value(index, param.to_sql())?;
            }
        }
        if self.params.len() == expected {
            Ok(())
        } else {
            Err(Error::ParameterCount {
                expected,
                actual: self.params.len(),
            })
        }
    }

    fn bind_value(&mut self, index: c_int, value: Value<'params>) -> Result<(), Error> {
        let stmt = self.statement.handle.as_ptr();
        // SAFETY: the statement is live and the index is in range. With
        // SQLITE_STATIC, the guard holds the inputs until bindings are cleared.
        let code = unsafe {
            match value {
                Value::Null => sqlite3_bind_null(stmt, index),
                Value::Integer(value) => sqlite3_bind_int64(stmt, index, value),
                Value::Real(value) if value.is_nan() => {
                    return Err(Error::InvalidInput("SQLite would bind NaN as NULL"));
                }
                Value::Real(value) => sqlite3_bind_double(stmt, index, value),
                Value::Text(value) => {
                    if value.as_bytes().contains(&0) {
                        return Err(Error::InvalidInput("text parameter contains NUL"));
                    }
                    let (data, len) = binding_bytes(value.as_bytes())?;
                    sqlite3_bind_text(stmt, index, data.cast(), len, None)
                }
                Value::Blob(value) => {
                    let (data, len) = binding_bytes(value)?;
                    sqlite3_bind_blob(stmt, index, data.cast(), len, None)
                }
            }
        };
        self.statement.database.check(code)
    }
}

impl Drop for Execution<'_, '_, '_> {
    fn drop(&mut self) {
        let stmt = self.statement.handle.as_ptr();
        // SAFETY: the statement and the borrowed parameters are live. Reset and
        // clear before the guard lets the statement or the parameters go.
        let (reset, clear) = unsafe { (sqlite3_reset(stmt), sqlite3_clear_bindings(stmt)) };
        *self.cleanup_code = if reset == SQLITE_OK { clear } else { reset };
    }
}

fn binding_bytes(value: &[u8]) -> Result<(*const u8, c_int), Error> {
    let len = c_int::try_from(value.len())
        .map_err(|_| Error::InvalidInput("parameter is too large for SQLite"))?;
    // Pass addressable storage for empty values. SQLite interprets NULL as SQL NULL.
    let data = if value.is_empty() {
        c"".as_ptr().cast()
    } else {
        value.as_ptr()
    };
    Ok((data, len))
}

fn append_field(buffer: &mut Vec<u8>, value: Option<&[u8]>) -> Result<(), Error> {
    let bytes = value.unwrap_or_default();
    let len = if value.is_some() {
        i32::try_from(bytes.len())
            .map_err(|_| Error::Protocol("SQLite field is too large for a DataRow"))?
    } else {
        -1
    };
    buffer.try_reserve(4 + bytes.len())?;
    buffer.extend_from_slice(&len.to_be_bytes());
    buffer.extend_from_slice(bytes);
    Ok(())
}

#[cfg(feature = "sqlite-async")]
fn numbered_argument(name: &CStr) -> Result<usize, Error> {
    let [b'$' | b'?', digits @ ..] = name.to_bytes() else {
        return Err(Error::InvalidInput("unsupported SQLite parameter name"));
    };
    std::str::from_utf8(digits)
        .ok()
        .filter(|name| name.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|name| name.parse::<usize>().ok())
        .filter(|&index| index != 0)
        .ok_or(Error::InvalidInput(
            "SQLite parameter number must be a positive integer",
        ))
}

fn only_sql_trivia(mut tail: &[u8]) -> bool {
    // Compiling a second statement to check the tail could execute some PRAGMAs.
    loop {
        match tail {
            [] => return true,
            [b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b';', rest @ ..]
            | [0xef, 0xbb, 0xbf, rest @ ..] => tail = rest,
            [b'-', b'-', rest @ ..] => {
                let Some(end) = rest.iter().position(|&byte| byte == b'\n') else {
                    return true;
                };
                tail = &rest[end + 1..];
            }
            [b'/', b'*', rest @ ..] if !rest.is_empty() => {
                let Some(end) = rest.windows(2).position(|pair| pair == b"*/") else {
                    return true;
                };
                tail = &rest[end + 2..];
            }
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_count_ignores_trigger_changes_and_earlier_writes() {
        let mut buffer = Vec::new();
        let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        db.execute("CREATE TABLE item (id INTEGER PRIMARY KEY)", &[])
            .unwrap();
        db.execute(
            concat!(
                "CREATE TRIGGER extra_item AFTER INSERT ON item WHEN NEW.id = 1 ",
                "BEGIN INSERT INTO item VALUES (2); END"
            ),
            &[],
        )
        .unwrap();
        assert_eq!(db.execute("INSERT INTO item VALUES (1)", &[]).unwrap(), 1);
        assert_eq!(
            db.execute("CREATE TABLE auxiliary (id INTEGER)", &[])
                .unwrap(),
            0
        );
        assert_eq!(db.execute("DELETE FROM item WHERE id = 3", &[]).unwrap(), 0);
        assert!(db.execute("DELETE FROM item RETURNING id", &[]).is_err());
        assert_eq!(db.execute("DELETE FROM item", &[]).unwrap(), 2);
    }

    #[test]
    fn accepts_trigger_body_and_trailing_comments_but_rejects_a_second_statement() {
        let mut buffer = Vec::new();
        let mut database = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        database
            .query("CREATE TABLE events (value INTEGER)", &[])
            .unwrap();
        database
            .query(
                "CREATE TRIGGER follow_up AFTER INSERT ON events WHEN NEW.value = 1 \
                 BEGIN INSERT INTO events VALUES (2); END; /* comment ; */ -- trailing",
                &[],
            )
            .unwrap();
        assert!(matches!(
            database.query("INSERT INTO events VALUES (1); DELETE FROM events", &[]),
            Err(Error::InvalidInput(_)),
        ));
        let count = |database: &mut SqliteConnection<'_>| {
            let response = database.query("SELECT COUNT(*) FROM events", &[]).unwrap();
            i64::try_from(
                response
                    .rows()
                    .next()
                    .unwrap()
                    .fields()
                    .next()
                    .unwrap()
                    .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(count(&mut database), 0);
        database
            .query("INSERT INTO events VALUES (1)", &[])
            .unwrap();
        assert_eq!(count(&mut database), 2);
    }

    #[test]
    fn batch_executes_triggers_and_counts_only_direct_changes() {
        let mut buffer = Vec::new();
        let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        assert_eq!(
            db.batch_execute_count(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE item(id INTEGER PRIMARY KEY);
                 CREATE TABLE audit(message TEXT);
                 CREATE TRIGGER update_audit AFTER INSERT ON item BEGIN
                   INSERT INTO audit VALUES ('first;arbitrary');
                   INSERT INTO audit VALUES ('second');
                 END;
                 INSERT INTO item VALUES (1), (2);
                 SELECT * FROM item;
                 UPDATE item SET id = 3 WHERE id = 2;
                 DELETE FROM item WHERE id = 10;
                 CREATE INDEX audit_message ON audit(message); -- trailing"
            )
            .unwrap(),
            3
        );
        assert_eq!(db.last_insert_rowid(), 2);
        assert_eq!(
            db.query_scalar::<i64>("SELECT COUNT(*) FROM audit", &[])
                .unwrap(),
            4
        );
        assert!(db.batch_execute("\0").is_err());
    }

    #[test]
    fn errors_expose_sqlite_extended_codes_and_messages() {
        let mut buffer = Vec::new();
        let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        db.batch_execute(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE item(id INTEGER PRIMARY KEY, label TEXT UNIQUE NOT NULL);
             CREATE TABLE link(item_id REFERENCES item(id), kind CHECK(kind > 0));
             INSERT INTO item VALUES (1, 'label');",
        )
        .unwrap();
        let error = |db: &mut SqliteConnection<'_>, sql| match db.execute(sql, &[]).unwrap_err() {
            Error::Sqlite(error) => error,
            other => panic!("unexpected error: {other}"),
        };
        let duplicate = error(&mut db, "INSERT INTO item VALUES (2, 'label')");
        assert!(duplicate.is_unique_violation());
        assert_eq!(duplicate.primary_code(), Some(SQLITE_CONSTRAINT));
        assert_eq!(duplicate.extended_code(), Some(SQLITE_CONSTRAINT_UNIQUE));
        assert!(duplicate.message().unwrap().contains("item.label"));
        assert!(error(&mut db, "INSERT INTO item VALUES (1, 'other')").is_unique_violation());
        assert!(error(&mut db, "INSERT INTO item VALUES (2, NULL)").is_not_null_violation());
        assert!(error(&mut db, "INSERT INTO link VALUES (2, 1)").is_foreign_key_violation());
        assert!(error(&mut db, "INSERT INTO link VALUES (1, 0)").is_check_violation());
        assert!(error(&mut db, "NOT A SQL STATEMENT").message().is_some());
    }

    #[test]
    fn update_commit_and_rollback_hooks_follow_transaction_outcomes() {
        use std::sync::mpsc::channel;

        #[derive(Debug, PartialEq, Eq)]
        enum Event {
            Row(SqliteOperation, i64),
            Commit,
            Rollback,
        }

        let mut buffer = Vec::new();
        let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        db.batch_execute("CREATE TABLE item(id INTEGER PRIMARY KEY, value INTEGER)")
            .unwrap();
        let (notify, events) = channel();
        let changed = notify.clone();
        db.set_update_hook(move |change| {
            assert_eq!((change.database, change.table), ("main", "item"));
            changed
                .send(Event::Row(change.operation, change.rowid))
                .unwrap();
        });
        let committed = notify.clone();
        db.set_commit_hook(move || {
            committed.send(Event::Commit).unwrap();
            true
        });
        db.set_rollback_hook(move || notify.send(Event::Rollback).unwrap());

        assert!(db.is_autocommit());
        db.batch_execute("BEGIN; INSERT INTO item VALUES (5, 10)")
            .unwrap();
        assert!(!db.is_autocommit());
        db.batch_execute("ROLLBACK; BEGIN; INSERT INTO item VALUES (6, 20); COMMIT")
            .unwrap();
        assert!(db.is_autocommit());
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            [
                Event::Row(SqliteOperation::Insert, 5),
                Event::Rollback,
                Event::Row(SqliteOperation::Insert, 6),
                Event::Commit,
            ]
        );

        db.remove_update_hook();
        db.set_commit_hook(|| false);
        assert!(db.execute("UPDATE item SET value = 30", &[]).is_err());
        assert_eq!(events.try_recv().unwrap(), Event::Rollback);
        db.remove_rollback_hook();
        db.remove_commit_hook();
        assert_eq!(
            db.query_scalar::<i64>("SELECT value FROM item", &[])
                .unwrap(),
            20
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn panicking_hooks_do_not_unwind_into_sqlite() {
        let mut buffer = Vec::new();
        let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        db.batch_execute("CREATE TABLE item(id INTEGER PRIMARY KEY)")
            .unwrap();
        db.set_update_hook(|_| panic!("update hook"));
        db.set_commit_hook(|| panic!("commit hook"));
        db.set_rollback_hook(|| panic!("rollback hook"));
        assert!(db.execute("INSERT INTO item VALUES (1)", &[]).is_err());
        assert!(db.is_autocommit());
        assert_eq!(
            db.query_scalar::<i64>("SELECT COUNT(*) FROM item", &[])
                .unwrap(),
            0
        );
    }

    #[test]
    fn statement_column_names_include_aliases_without_rows() {
        let mut buffer = Vec::new();
        let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        let mut statement = db
            .prepare("SELECT 1 AS first, 'x' AS second WHERE FALSE")
            .unwrap();
        assert_eq!(statement.column_count().unwrap(), 2);
        assert_eq!(statement.column_name(0).as_deref(), Some("first"));
        assert_eq!(statement.column_name(1).as_deref(), Some("second"));
        assert_eq!(statement.column_name(2), None);
        assert_eq!(statement.query(&[]).unwrap().rows().count(), 0);
        assert_eq!(statement.column_name(0).as_deref(), Some("first"));
    }

    #[cfg(feature = "sqlite-async")]
    #[test]
    fn numbered_parameters_preserve_dollar_order_and_sqlite_positional_slots() {
        let mut buffer = Vec::new();
        let mut db = SqliteConnection::open(":memory:", &mut buffer).unwrap();
        for (sql, params, expected) in [
            ("SELECT $2 * 10 + $1", &[&1_i64, &2_i64][..], 21),
            ("SELECT ?2 * 10 + ?", &[&1_i64, &2_i64, &3_i64][..], 23),
        ] {
            let params = params
                .iter()
                .map(|&value| value as &dyn ToSql)
                .collect::<Vec<_>>();
            let mut statement = db.prepare(sql).unwrap();
            let response = statement.query_numbered(&params).unwrap();
            let field = response
                .rows()
                .next()
                .unwrap()
                .fields()
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(i64::try_from(field).unwrap(), expected);
        }
    }
}
