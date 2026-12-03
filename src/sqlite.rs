use std::ffi::{CString, c_char, c_int, c_void};
use std::ops::Range;
use std::path::Path;
use std::ptr::{self, NonNull};
use std::{slice, str};

use crate::{ColumnType, Error, Param};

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
struct SqliteConnection {
    _private: [u8; 0],
}

#[repr(C)]
struct SqliteStatement {
    _private: [u8; 0],
}

type Destructor = Option<unsafe extern "C" fn(*mut c_void)>;

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_open(filename: *const c_char, db: *mut *mut SqliteConnection) -> c_int;
    fn sqlite3_close_v2(db: *mut SqliteConnection) -> c_int;
    fn sqlite3_errcode(db: *mut SqliteConnection) -> c_int;
    fn sqlite3_prepare_v2(
        db: *mut SqliteConnection,
        sql: *const c_char,
        len: c_int,
        stmt: *mut *mut SqliteStatement,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_finalize(stmt: *mut SqliteStatement) -> c_int;
    fn sqlite3_reset(stmt: *mut SqliteStatement) -> c_int;
    fn sqlite3_clear_bindings(stmt: *mut SqliteStatement) -> c_int;
    fn sqlite3_bind_parameter_count(stmt: *mut SqliteStatement) -> c_int;
    fn sqlite3_bind_null(stmt: *mut SqliteStatement, index: c_int) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut SqliteStatement, index: c_int, value: i64) -> c_int;
    fn sqlite3_bind_double(stmt: *mut SqliteStatement, index: c_int, value: f64) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut SqliteStatement,
        index: c_int,
        value: *const c_char,
        len: c_int,
        destructor: Destructor,
    ) -> c_int;
    fn sqlite3_bind_blob(
        stmt: *mut SqliteStatement,
        index: c_int,
        value: *const c_void,
        len: c_int,
        destructor: Destructor,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut SqliteStatement) -> c_int;
    fn sqlite3_column_count(stmt: *mut SqliteStatement) -> c_int;
    fn sqlite3_column_type(stmt: *mut SqliteStatement, index: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut SqliteStatement, index: c_int) -> i64;
    fn sqlite3_column_double(stmt: *mut SqliteStatement, index: c_int) -> f64;
    fn sqlite3_column_text(stmt: *mut SqliteStatement, index: c_int) -> *const u8;
    fn sqlite3_column_blob(stmt: *mut SqliteStatement, index: c_int) -> *const c_void;
    fn sqlite3_column_bytes(stmt: *mut SqliteStatement, index: c_int) -> c_int;
}

pub(crate) struct Database {
    handle: NonNull<SqliteConnection>,
}

impl Database {
    pub(crate) fn open(path: &Path) -> Result<Self, Error> {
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

    pub(crate) fn query(
        &mut self,
        buffer: &mut Vec<u8>,
        sql: &str,
        params: &[Param<'_>],
        columns: &[ColumnType],
    ) -> Result<Range<usize>, Error> {
        validate_params(params)?;
        self.compile(sql)?.execute(buffer, params, columns)
    }

    pub(crate) fn prepare(
        &mut self,
        sql: &str,
        parameter_count: usize,
    ) -> Result<Statement<'_>, Error> {
        let statement = self.compile(sql)?;
        statement.check_parameter_count(parameter_count)?;
        Ok(statement)
    }

    fn compile(&mut self, sql: &str) -> Result<Statement<'_>, Error> {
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
        let statement = Statement {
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

pub(crate) struct Statement<'db> {
    handle: NonNull<SqliteStatement>,
    database: &'db mut Database,
}

impl Statement<'_> {
    pub(crate) fn query(
        &mut self,
        buffer: &mut Vec<u8>,
        params: &[Param<'_>],
        columns: &[ColumnType],
    ) -> Result<Range<usize>, Error> {
        validate_params(params)?;
        self.execute(buffer, params, columns)
    }

    fn execute(
        &mut self,
        buffer: &mut Vec<u8>,
        params: &[Param<'_>],
        columns: &[ColumnType],
    ) -> Result<Range<usize>, Error> {
        let parameter_count = self.check_parameter_count(params.len())?;
        let field_count = i16::try_from(columns.len())
            .map_err(|_| Error::InvalidInput("too many columns for a DataRow"))?;

        buffer.clear();
        let mut cleanup_code = SQLITE_OK;
        let result = Execution {
            statement: self,
            params,
            cleanup_code: &mut cleanup_code,
        }
        .run(buffer, parameter_count, columns, field_count);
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

    fn check_column_count(&self, expected: usize) -> Result<(), Error> {
        // SAFETY: the statement is live for this call.
        let actual = unsafe { sqlite3_column_count(self.handle.as_ptr()) } as usize;
        if actual == expected {
            Ok(())
        } else {
            Err(Error::ColumnCount { expected, actual })
        }
    }

    fn append_row(
        &mut self,
        buffer: &mut Vec<u8>,
        columns: &[ColumnType],
        field_count: i16,
    ) -> Result<(), Error> {
        let row_start = buffer.len();
        buffer.try_reserve(7 + 4 * columns.len())?;
        buffer.extend_from_slice(&[b'D', 0, 0, 0, 0]);
        buffer.extend_from_slice(&field_count.to_be_bytes());
        for (index, &expected) in columns.iter().enumerate() {
            self.append_column(buffer, index, expected)?;
        }
        let len = i32::try_from(buffer.len() - row_start - 1)
            .map_err(|_| Error::Protocol("SQLite row is too large for a DataRow"))?;
        buffer[row_start + 1..row_start + 5].copy_from_slice(&len.to_be_bytes());
        Ok(())
    }

    fn append_column(
        &mut self,
        buffer: &mut Vec<u8>,
        column: usize,
        expected: ColumnType,
    ) -> Result<(), Error> {
        let stmt = self.handle.as_ptr();
        let index = column as c_int;
        // SAFETY: sqlite3_step returned SQLITE_ROW and the column count was checked.
        let storage = unsafe { sqlite3_column_type(stmt, index) };
        match (storage, expected) {
            (SQLITE_NULL, _) => append_field(buffer, None),
            (SQLITE_INTEGER, ColumnType::I64) => {
                // SAFETY: this is an in-range INTEGER column on the current row.
                let value = unsafe { sqlite3_column_int64(stmt, index) };
                append_field(buffer, Some(&value.to_be_bytes()))
            }
            (SQLITE_FLOAT, ColumnType::F64) => {
                // SAFETY: this is an in-range FLOAT column on the current row.
                let value = unsafe { sqlite3_column_double(stmt, index) };
                append_field(buffer, Some(&value.to_be_bytes()))
            }
            (SQLITE_TEXT, ColumnType::Text) => {
                // SAFETY: this is an in-range TEXT column on the current row.
                let data = unsafe { sqlite3_column_text(stmt, index) };
                let bytes = self.column_bytes(index, data, false)?;
                if bytes.contains(&0) || str::from_utf8(bytes).is_err() {
                    return Err(Error::Protocol("SQLite TEXT must be UTF-8 without NUL"));
                }
                append_field(buffer, Some(bytes))
            }
            (SQLITE_BLOB, ColumnType::Blob) => {
                // SAFETY: this is an in-range BLOB column on the current row.
                let data = unsafe { sqlite3_column_blob(stmt, index) };
                append_field(buffer, Some(self.column_bytes(index, data.cast(), true)?))
            }
            _ => Err(Error::ColumnType { column, expected }),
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
                Err(Error::Sqlite { code })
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

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        // SAFETY: the owned statement is finalized once while its connection lives.
        unsafe { sqlite3_finalize(self.handle.as_ptr()) };
    }
}

struct Execution<'stmt, 'db, 'params> {
    statement: &'stmt mut Statement<'db>,
    params: &'params [Param<'params>],
    cleanup_code: &'stmt mut c_int,
}

impl Execution<'_, '_, '_> {
    fn run(
        mut self,
        buffer: &mut Vec<u8>,
        parameter_count: c_int,
        columns: &[ColumnType],
        field_count: i16,
    ) -> Result<(), Error> {
        self.bind(parameter_count)?;
        let stmt = self.statement.handle.as_ptr();
        // SAFETY: this statement is live, reset and fully bound.
        let mut code = unsafe { sqlite3_step(stmt) };
        if code == SQLITE_ROW {
            // Automatic reprepare during sqlite3_step can change SELECT * arity.
            self.statement.check_column_count(columns.len())?;
        }
        loop {
            match code {
                SQLITE_ROW => self.statement.append_row(buffer, columns, field_count)?,
                SQLITE_DONE => return Ok(()),
                _ => return Err(Error::Sqlite { code }),
            }
            // SAFETY: the statement is live and no column data is borrowed.
            code = unsafe { sqlite3_step(stmt) };
        }
    }

    fn bind(&mut self, count: c_int) -> Result<(), Error> {
        let stmt = self.statement.handle.as_ptr();
        for (index, param) in (1..=count).zip(self.params.iter().copied()) {
            // SAFETY: the statement is live and reset and the index is in range.
            // For SQLite's STATIC binding mode (None), the guard holds params
            // until after clearing every binding, including during unwinding.
            let code = unsafe {
                match param {
                    Param::Null
                    | Param::TypedText { value: None, .. }
                    | Param::TypedBinary { value: None, .. } => sqlite3_bind_null(stmt, index),
                    Param::I16(value) => sqlite3_bind_int64(stmt, index, i64::from(value)),
                    Param::I32(value) => sqlite3_bind_int64(stmt, index, i64::from(value)),
                    Param::I64(value) => sqlite3_bind_int64(stmt, index, value),
                    Param::Bool(value) => sqlite3_bind_int64(stmt, index, i64::from(value)),
                    Param::F32(value) => sqlite3_bind_double(stmt, index, f64::from(value)),
                    Param::F64(value) => sqlite3_bind_double(stmt, index, value),
                    Param::Text(value)
                    | Param::TypedText {
                        value: Some(value), ..
                    } => {
                        let (data, len) = binding_bytes(value.as_bytes())?;
                        sqlite3_bind_text(stmt, index, data.cast(), len, None)
                    }
                    Param::Blob(value)
                    | Param::TypedBinary {
                        value: Some(value), ..
                    } => {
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

fn validate_params(params: &[Param<'_>]) -> Result<(), Error> {
    if params.iter().any(|param| match param {
        Param::F32(value) => value.is_nan(),
        Param::F64(value) => value.is_nan(),
        _ => false,
    }) {
        Err(Error::InvalidInput("SQLite would bind NaN as NULL"))
    } else {
        Ok(())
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
        Err(Error::Sqlite { code })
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
    fn accepts_trigger_body_and_trailing_comments_but_rejects_a_second_statement() {
        let mut database = Database::open(Path::new(":memory:")).unwrap();
        let mut buffer = Vec::new();
        database
            .query(&mut buffer, "CREATE TABLE events (value INTEGER)", &[], &[])
            .unwrap();
        database
            .query(
                &mut buffer,
                "CREATE TRIGGER follow_up AFTER INSERT ON events WHEN NEW.value = 1 \
                 BEGIN INSERT INTO events VALUES (2); END; /* comment ; */ -- trailing",
                &[],
                &[],
            )
            .unwrap();
        assert!(matches!(
            database.query(
                &mut buffer,
                "INSERT INTO events VALUES (1); DELETE FROM events",
                &[],
                &[],
            ),
            Err(Error::InvalidInput(_)),
        ));
        database
            .query(
                &mut buffer,
                "SELECT COUNT(*) FROM events",
                &[],
                &[ColumnType::I64],
            )
            .unwrap();
        assert_eq!(&buffer[11..], &0_i64.to_be_bytes());

        database
            .query(&mut buffer, "INSERT INTO events VALUES (1)", &[], &[])
            .unwrap();
        database
            .query(
                &mut buffer,
                "SELECT COUNT(*) FROM events",
                &[],
                &[ColumnType::I64],
            )
            .unwrap();
        assert_eq!(&buffer[11..], &2_i64.to_be_bytes());
    }
}
