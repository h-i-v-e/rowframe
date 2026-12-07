//! SQLite connections and native result encoding.

use std::ffi::{CString, c_char, c_int, c_void};
use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::slice;

use crate::{Connection, Error, FieldFormat, Response, Statement, validate_sql};

mod param;
pub use param::{ToSql, Value, ValueType};

/// A SQLite bind or execution error.
#[derive(Debug)]
#[non_exhaustive]
pub enum SqliteError {
    /// A result code returned by SQLite.
    Code { code: i32 },
    /// A bound value conflicts with the declared storage class.
    ParameterType {
        parameter: usize,
        expected: ValueType,
        actual: ValueType,
    },
}

impl fmt::Display for SqliteError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code { code } => write!(out, "SQLite error {code}"),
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
        let db = statement.database.handle.as_ptr();
        // SAFETY: the compiled statement holds the live connection exclusively.
        let before = unsafe { sqlite3_total_changes64(db) };
        statement.execute(self.buffer, params, None)?;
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
        let range = self
            .database
            .compile(sql)?
            .execute(self.buffer, params, None)?;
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

impl Statement for SqliteStatement<'_, '_> {
    type Parameter<'a> = dyn ToSql + 'a;

    fn query(&mut self, params: &[&dyn ToSql]) -> Result<Response<'_>, Error> {
        let range = self
            .compiled
            .execute(self.buffer, params, self.parameter_types)?;
        Ok(Response::new(
            &self.buffer[range],
            FieldFormat::Binary.into(),
        ))
    }
}

const SQLITE_OK: c_int = 0;
const SQLITE_NOMEM: c_int = 7;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;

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
    fn sqlite3_changes64(db: *mut ConnectionHandle) -> i64;
    fn sqlite3_total_changes64(db: *mut ConnectionHandle) -> i64;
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
    fn sqlite3_column_count(stmt: *mut StatementHandle) -> c_int;
    fn sqlite3_column_type(stmt: *mut StatementHandle, index: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut StatementHandle, index: c_int) -> i64;
    fn sqlite3_column_double(stmt: *mut StatementHandle, index: c_int) -> f64;
    fn sqlite3_column_text(stmt: *mut StatementHandle, index: c_int) -> *const u8;
    fn sqlite3_column_blob(stmt: *mut StatementHandle, index: c_int) -> *const c_void;
    fn sqlite3_column_bytes(stmt: *mut StatementHandle, index: c_int) -> c_int;
}

struct Database {
    handle: NonNull<ConnectionHandle>,
}

impl Database {
    fn open(path: &Path) -> Result<Self, Error> {
        let filename = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| Error::InvalidInput("SQLite path contains NUL"))?;
        let mut handle = ptr::null_mut();
        // SAFETY: filename is a live C string and handle is writable.
        let code = unsafe { sqlite3_open(filename.as_ptr(), &mut handle) };
        // SQLite can return a connection that must be closed even when opening fails.
        let database = NonNull::new(handle).map(|handle| Self { handle });
        check(code)?;
        database.ok_or(Error::Protocol("SQLite opened a null connection"))
    }

    fn compile(&mut self, sql: &str) -> Result<CompiledStatement<'_>, Error> {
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
        check(code)?;
        let handle = NonNull::new(handle).ok_or(Error::InvalidInput(
            "SQL must contain exactly one statement",
        ))?;
        let statement = CompiledStatement {
            handle,
            database: self,
        };
        let tail = tail
            .addr()
            .checked_sub(sql.as_ptr().addr())
            .and_then(|offset| sql.as_bytes().get(offset..))
            .ok_or(Error::Protocol("SQLite returned an invalid SQL tail"))?;
        if !only_sql_trivia(tail) {
            return Err(Error::InvalidInput(
                "SQL must contain exactly one statement",
            ));
        }
        Ok(statement)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: the owned connection is closed once, after borrowing statements.
        unsafe { sqlite3_close_v2(self.handle.as_ptr()) };
    }
}

struct CompiledStatement<'db> {
    handle: NonNull<StatementHandle>,
    database: &'db mut Database,
}

impl CompiledStatement<'_> {
    fn execute(
        &mut self,
        buffer: &mut Vec<u8>,
        params: &[&dyn ToSql],
        parameter_types: Option<&[ValueType]>,
    ) -> Result<Range<usize>, Error> {
        let parameter_count = self.check_parameter_count(params.len())?;
        buffer.clear();
        let mut cleanup_code = SQLITE_OK;
        let result = Execution {
            statement: self,
            params,
            cleanup_code: &mut cleanup_code,
        }
        .run(buffer, parameter_count, parameter_types);
        if let Err(error) = result.and(check(cleanup_code)) {
            buffer.clear();
            return Err(error);
        }
        Ok(0..buffer.len())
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
        let stmt = self.handle.as_ptr();
        // SAFETY: sqlite3_step returned SQLITE_ROW and index is in range.
        let storage = unsafe { sqlite3_column_type(stmt, index) };
        match storage {
            SQLITE_NULL => append_field(buffer, None),
            SQLITE_INTEGER => {
                // SAFETY: this is an in-range INTEGER column on the current row.
                let value = unsafe { sqlite3_column_int64(stmt, index) };
                append_field(buffer, Some(&value.to_be_bytes()))
            }
            SQLITE_FLOAT => {
                // SAFETY: this is an in-range FLOAT column on the current row.
                let value = unsafe { sqlite3_column_double(stmt, index) };
                append_field(buffer, Some(&value.to_be_bytes()))
            }
            SQLITE_TEXT => {
                // SAFETY: this is an in-range TEXT column on the current row.
                let data = unsafe { sqlite3_column_text(stmt, index) };
                append_field(buffer, Some(self.column_bytes(index, data, false)?))
            }
            SQLITE_BLOB => {
                // SAFETY: this is an in-range BLOB column on the current row.
                let data = unsafe { sqlite3_column_blob(stmt, index) };
                append_field(buffer, Some(self.column_bytes(index, data.cast(), true)?))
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
                Err(SqliteError::Code { code }.into())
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
    fn run(
        mut self,
        buffer: &mut Vec<u8>,
        parameter_count: c_int,
        parameter_types: Option<&[ValueType]>,
    ) -> Result<(), Error> {
        self.bind(parameter_count, parameter_types)?;
        let stmt = self.statement.handle.as_ptr();
        // SAFETY: this statement is live, reset and fully bound.
        let mut code = unsafe { sqlite3_step(stmt) };
        if code == SQLITE_ROW {
            // Read the count after the first step so SQLite can reprepare first.
            let field_count = self.statement.field_count()?;
            while code == SQLITE_ROW {
                self.statement.append_row(buffer, field_count)?;
                // SAFETY: the statement is live and no column data is borrowed.
                code = unsafe { sqlite3_step(stmt) };
            }
        }
        match code {
            SQLITE_DONE => Ok(()),
            _ => Err(SqliteError::Code { code }.into()),
        }
    }

    fn bind(&mut self, count: c_int, types: Option<&[ValueType]>) -> Result<(), Error> {
        let stmt = self.statement.handle.as_ptr();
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
            check(code)?;
        }
        Ok(())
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

fn check(code: c_int) -> Result<(), Error> {
    if code == SQLITE_OK {
        Ok(())
    } else {
        Err(SqliteError::Code { code }.into())
    }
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
}
