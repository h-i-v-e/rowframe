//! Owned SQLite connection callbacks.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};

use super::{ConnectionHandle, SqliteConnection};

const SQLITE_DELETE: c_int = 9;
const SQLITE_INSERT: c_int = 18;
const SQLITE_UPDATE: c_int = 23;

/// A row operation reported by a SQLite update hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SqliteOperation {
    Insert,
    Update,
    Delete,
    Unknown(i32),
}

/// A notification for a change to one row of a SQLite rowid table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateHookResult<'a> {
    pub operation: SqliteOperation,
    pub database: &'a str,
    pub table: &'a str,
    pub rowid: i64,
}

impl SqliteConnection<'_> {
    /// Install a callback for row updates, replacing the previous update hook.
    ///
    /// SQLite runs the callback synchronously and can still roll back the change.
    /// The callback must avoid using the same connection. Panics are caught.
    pub fn set_update_hook<F>(&mut self, callback: F)
    where
        F: FnMut(UpdateHookResult<'_>) + Send + 'static,
    {
        let callback = Box::into_raw(Box::new(callback));
        // SAFETY: the live connection is borrowed exclusively. The box stays
        // alive until replacing or unregistering the callback on this connection.
        unsafe {
            sqlite3_update_hook(
                self.database.handle.as_ptr(),
                Some(call_update::<F>),
                callback.cast(),
            );
        }
        self.database.hooks.update = Some(Callback(callback));
    }

    /// Install a callback before a transaction commits, replacing the previous hook.
    ///
    /// Return `true` to allow commit. Returning `false` or panicking makes SQLite
    /// roll the transaction back. The callback must avoid using this connection.
    pub fn set_commit_hook<F>(&mut self, callback: F)
    where
        F: FnMut() -> bool + Send + 'static,
    {
        let callback = Box::into_raw(Box::new(callback));
        // SAFETY: the live connection is borrowed exclusively. The box stays
        // alive until replacing or unregistering the callback on this connection.
        unsafe {
            sqlite3_commit_hook(
                self.database.handle.as_ptr(),
                Some(call_commit::<F>),
                callback.cast(),
            );
        }
        self.database.hooks.commit = Some(Callback(callback));
    }

    /// Install a transaction rollback callback, replacing the previous hook.
    ///
    /// The callback must avoid using the same connection. Panics are caught.
    pub fn set_rollback_hook<F>(&mut self, callback: F)
    where
        F: FnMut() + Send + 'static,
    {
        let callback = Box::into_raw(Box::new(callback));
        // SAFETY: the live connection is borrowed exclusively. The box stays
        // alive until replacing or unregistering the callback on this connection.
        unsafe {
            sqlite3_rollback_hook(
                self.database.handle.as_ptr(),
                Some(call_rollback::<F>),
                callback.cast(),
            );
        }
        self.database.hooks.rollback = Some(Callback(callback));
    }

    /// Remove the connection's row update callback.
    pub fn remove_update_hook(&mut self) {
        // SAFETY: the connection is live and no callback is active.
        unsafe { sqlite3_update_hook(self.database.handle.as_ptr(), None, ptr::null_mut()) };
        self.database.hooks.update = None;
    }

    /// Remove the connection's transaction commit callback.
    pub fn remove_commit_hook(&mut self) {
        // SAFETY: the connection is live and no callback is active.
        unsafe { sqlite3_commit_hook(self.database.handle.as_ptr(), None, ptr::null_mut()) };
        self.database.hooks.commit = None;
    }

    /// Remove the connection's transaction rollback callback.
    pub fn remove_rollback_hook(&mut self) {
        // SAFETY: the connection is live and no callback is active.
        unsafe { sqlite3_rollback_hook(self.database.handle.as_ptr(), None, ptr::null_mut()) };
        self.database.hooks.rollback = None;
    }
}

#[derive(Default)]
pub(super) struct Hooks {
    update: Option<Callback<UpdateCallback>>,
    commit: Option<Callback<dyn FnMut() -> bool + Send>>,
    rollback: Option<Callback<dyn FnMut() + Send>>,
}

impl Hooks {
    pub(super) fn unregister(&self, database: NonNull<ConnectionHandle>) {
        // SAFETY: called before closing the live, exclusively owned connection.
        // The callback objects are still owned by these fields.
        unsafe {
            if self.update.is_some() {
                sqlite3_update_hook(database.as_ptr(), None, ptr::null_mut());
            }
            if self.commit.is_some() {
                sqlite3_commit_hook(database.as_ptr(), None, ptr::null_mut());
            }
            if self.rollback.is_some() {
                sqlite3_rollback_hook(database.as_ptr(), None, ptr::null_mut());
            }
        }
    }
}

struct Callback<F: ?Sized>(*mut F);

impl<F: ?Sized> Drop for Callback<F> {
    fn drop(&mut self) {
        // SAFETY: this owns one Box allocation, and SQLite can no longer use it.
        unsafe { drop(Box::from_raw(self.0)) };
    }
}

unsafe extern "C" fn call_update<F>(
    context: *mut c_void,
    operation: c_int,
    database: *const c_char,
    table: *const c_char,
    rowid: i64,
) where
    F: FnMut(UpdateHookResult<'_>),
{
    guard_callback(|| {
        // SAFETY: the registration holds context as its private Box<F>. SQLite
        // invokes callbacks synchronously and lends both C strings for the call.
        let (callback, database, table) = unsafe {
            (
                &mut *context.cast::<F>(),
                CStr::from_ptr(database),
                CStr::from_ptr(table),
            )
        };
        let (Ok(database), Ok(table)) = (database.to_str(), table.to_str()) else {
            return;
        };
        let operation = match operation {
            SQLITE_INSERT => SqliteOperation::Insert,
            SQLITE_UPDATE => SqliteOperation::Update,
            SQLITE_DELETE => SqliteOperation::Delete,
            code => SqliteOperation::Unknown(code),
        };
        callback(UpdateHookResult {
            operation,
            database,
            table,
            rowid,
        });
    });
}

unsafe extern "C" fn call_commit<F: FnMut() -> bool>(context: *mut c_void) -> c_int {
    // SAFETY: the registration holds context as its private Box<F>, and SQLite
    // invokes callbacks synchronously with exclusive access to this connection.
    let callback = unsafe { &mut *context.cast::<F>() };
    c_int::from(!guard_callback(callback).unwrap_or(false))
}

unsafe extern "C" fn call_rollback<F: FnMut()>(context: *mut c_void) {
    // SAFETY: the registration holds context as its private Box<F>, and SQLite
    // invokes callbacks synchronously with exclusive access to this connection.
    let callback = unsafe { &mut *context.cast::<F>() };
    guard_callback(callback);
}

fn guard_callback<T>(callback: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(callback)) {
        Ok(output) => Some(output),
        Err(payload) => {
            // A custom panic payload can itself panic from Drop. Do not run its
            // destructor across SQLite's C callback boundary.
            std::mem::forget(payload);
            None
        }
    }
}

type UpdateCallback = dyn FnMut(UpdateHookResult<'_>) + Send;
type UpdateHook = unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *const c_char, i64);
type CommitHook = unsafe extern "C" fn(*mut c_void) -> c_int;
type RollbackHook = unsafe extern "C" fn(*mut c_void);

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_update_hook(
        db: *mut ConnectionHandle,
        callback: Option<UpdateHook>,
        context: *mut c_void,
    ) -> *mut c_void;
    fn sqlite3_commit_hook(
        db: *mut ConnectionHandle,
        callback: Option<CommitHook>,
        context: *mut c_void,
    ) -> *mut c_void;
    fn sqlite3_rollback_hook(
        db: *mut ConnectionHandle,
        callback: Option<RollbackHook>,
        context: *mut c_void,
    ) -> *mut c_void;
}
