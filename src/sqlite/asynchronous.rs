use std::borrow::Cow;
use std::io;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::thread;

use tokio::sync::{mpsc, oneshot};

use super::{SqliteConnection, SqliteRow, ToSql, UpdateHookResult, Value};
use crate::{Connection, Error, FieldFormat, FromSql, Response, RowSource, Rows, projection};

type Command = Box<dyn FnOnce(&mut Worker<'_>) + Send>;

/// A SQLite connection backed by a dedicated worker thread.
///
/// The worker owns the native connection for its lifetime. If a query future is
/// dropped, the worker skips it if possible. A statement that already started
/// can finish, including committing an autocommit write. Use a transaction to
/// group operations that should roll back together.
#[must_use]
#[derive(Debug)]
pub struct AsyncSqliteConnection {
    commands: mpsc::UnboundedSender<Command>,
    next_transaction: u64,
}

impl AsyncSqliteConnection {
    /// Open or create a database. Use `:memory:` for one private in-memory database.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        let (commands, pending) = mpsc::unbounded_channel::<Command>();
        let (ready, opened) = oneshot::channel();
        thread::Builder::new()
            .name("rowframe-sqlite".into())
            .spawn(move || {
                let mut buffer = Vec::new();
                let connection = match SqliteConnection::open(&path, &mut buffer) {
                    Ok(connection) => connection,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                if ready.send(Ok(())).is_ok() {
                    Worker {
                        connection,
                        transactions: Vec::new(),
                        usable: true,
                    }
                    .run(pending);
                }
            })?;
        opened.await.map_err(|_| worker_closed())??;
        Ok(Self {
            commands,
            next_transaction: 0,
        })
    }

    /// Execute one statement and return an owned result with borrowable rows.
    pub async fn query(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<AsyncSqliteResponse, Error> {
        let sql = sql.to_owned();
        let params = own_params(params);
        self.call(move |worker| {
            let params = parameter_refs(&params);
            let columns = {
                let mut stmt = worker.connection.prepare(&sql)?;
                stmt.query_numbered(&params)?;
                (0..stmt.column_count()?)
                    .map(|index| {
                        stmt.column_name(index)
                            .ok_or(Error::Protocol("missing SQLite column name"))
                    })
                    .collect::<Result<_, _>>()?
            };
            Ok(AsyncSqliteResponse {
                bytes: worker.connection.take_response_buffer(),
                columns,
            })
        })
        .await
    }

    /// Decode exactly one row with one column into a copyable value.
    pub async fn query_scalar<T: Copy + for<'row> FromSql<'row>>(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<T, Error> {
        projection::scalar(self.query(sql, params).await?.rows())
    }

    /// Decode an optional row with one column into a copyable value.
    ///
    /// The outer option represents row presence. Choose an optional value type
    /// to decode SQL NULL.
    pub async fn query_scalar_optional<T: Copy + for<'row> FromSql<'row>>(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<T>, Error> {
        projection::optional_scalar(self.query(sql, params).await?.rows())
    }

    /// Execute one statement, discarding rows and returning its direct change count.
    pub async fn execute(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, Error> {
        self.execute_owned(sql.to_owned(), own_params(params))
            .await
            .map(|result| result.rows_affected())
    }

    /// Execute a script without bind parameters, discarding any result rows.
    ///
    /// SQLite parses the statement boundaries. A failed statement stops the
    /// script. Enclose it in a transaction to make the script atomic.
    pub async fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        let sql = sql.to_owned();
        self.call(move |worker| worker.connection.batch_execute(&sql))
            .await
    }

    /// Return whether SQLite is outside a transaction.
    pub async fn is_autocommit(&mut self) -> Result<bool, Error> {
        self.call(|worker| Ok(worker.connection.is_autocommit()))
            .await
    }

    pub(super) fn is_closed(&self) -> bool {
        self.commands.is_closed()
    }

    /// Begin a deferred transaction or create a savepoint inside a Rowframe transaction.
    ///
    /// The returned guard exclusively borrows this connection.
    pub async fn begin(&mut self) -> Result<AsyncSqliteTransaction<'_>, Error> {
        self.start_transaction(TransactionMode::Deferred).await
    }

    /// Begin a top-level transaction and obtain a write reservation immediately.
    pub async fn begin_immediate(&mut self) -> Result<AsyncSqliteTransaction<'_>, Error> {
        self.start_transaction(TransactionMode::Immediate).await
    }

    /// Register a callback for SQLite row changes on the worker thread.
    pub async fn set_update_hook(
        &mut self,
        callback: impl FnMut(UpdateHookResult<'_>) + Send + 'static,
    ) -> Result<(), Error> {
        self.call(move |worker| {
            worker.connection.set_update_hook(callback);
            Ok(())
        })
        .await
    }

    /// Remove the update callback.
    pub async fn remove_update_hook(&mut self) -> Result<(), Error> {
        self.call(|worker| {
            worker.connection.remove_update_hook();
            Ok(())
        })
        .await
    }

    /// Register a callback that returns true to allow a commit.
    pub async fn set_commit_hook(
        &mut self,
        callback: impl FnMut() -> bool + Send + 'static,
    ) -> Result<(), Error> {
        self.call(move |worker| {
            worker.connection.set_commit_hook(callback);
            Ok(())
        })
        .await
    }

    /// Remove the commit callback.
    pub async fn remove_commit_hook(&mut self) -> Result<(), Error> {
        self.call(|worker| {
            worker.connection.remove_commit_hook();
            Ok(())
        })
        .await
    }

    /// Register a callback for SQLite transaction rollbacks on the worker thread.
    pub async fn set_rollback_hook(
        &mut self,
        callback: impl FnMut() + Send + 'static,
    ) -> Result<(), Error> {
        self.call(move |worker| {
            worker.connection.set_rollback_hook(callback);
            Ok(())
        })
        .await
    }

    /// Remove the rollback callback.
    pub async fn remove_rollback_hook(&mut self) -> Result<(), Error> {
        self.call(|worker| {
            worker.connection.remove_rollback_hook();
            Ok(())
        })
        .await
    }

    pub(super) async fn execute_owned(
        &mut self,
        sql: String,
        params: Vec<impl ToSql + Send + 'static>,
    ) -> Result<AsyncSqliteExecution, Error> {
        self.call(move |worker| {
            let rows_affected = worker
                .connection
                .execute_discard(&sql, &parameter_refs(&params))?;
            Ok(AsyncSqliteExecution {
                rows_affected,
                last_insert_rowid: worker.connection.last_insert_rowid(),
            })
        })
        .await
    }

    pub(super) async fn fetch_owned(
        &mut self,
        sql: String,
        params: Vec<impl ToSql + Send + 'static>,
        first_only: bool,
    ) -> Result<Vec<SqliteRow>, Error> {
        self.call(move |worker| {
            worker
                .connection
                .prepare(&sql)?
                .query_owned(&parameter_refs(&params), first_only)
        })
        .await
    }

    pub(super) async fn batch_execute_owned(
        &mut self,
        sql: String,
    ) -> Result<AsyncSqliteExecution, Error> {
        self.call(move |worker| {
            let rows_affected = worker.connection.batch_execute_count(&sql)?;
            Ok(AsyncSqliteExecution {
                rows_affected,
                last_insert_rowid: worker.connection.last_insert_rowid(),
            })
        })
        .await
    }

    pub(super) async fn stream_owned(
        &mut self,
        sql: String,
        params: Vec<impl ToSql + Send + 'static>,
    ) -> Result<mpsc::Receiver<Result<SqliteRow, Error>>, Error> {
        const BUFFERED_ROWS: usize = 32;
        let (sender, receiver) = mpsc::channel(BUFFERED_ROWS);
        self.commands
            .send(Box::new(move |worker| {
                if sender.is_closed() {
                    return;
                }
                let result = worker.connection.prepare(&sql).and_then(|mut statement| {
                    statement.stream_owned(&parameter_refs(&params), |row| {
                        sender.blocking_send(Ok(row)).is_ok()
                    })
                });
                if let Err(error) = result {
                    let _ = sender.blocking_send(Err(error));
                }
            }))
            .map_err(|_| worker_closed())?;
        Ok(receiver)
    }

    async fn start_transaction(
        &mut self,
        mode: TransactionMode,
    ) -> Result<AsyncSqliteTransaction<'_>, Error> {
        let id = self.next_transaction;
        self.next_transaction = self.next_transaction.wrapping_add(1);
        let transaction = AsyncSqliteTransaction {
            connection: self,
            id,
            finished: false,
        };
        // Construct the guard before awaiting. A cancelled start must still
        // roll back if SQLite opened the transaction before receiving the drop.
        transaction
            .connection
            .call(move |worker| worker.start_transaction(id, mode))
            .await?;
        Ok(transaction)
    }

    async fn call<T: Send + 'static>(
        &mut self,
        f: impl FnOnce(&mut Worker<'_>) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        let (response, reply) = oneshot::channel();
        self.commands
            .send(Box::new(move |worker| {
                if !response.is_closed() {
                    let _ = response.send(f(worker));
                }
            }))
            .map_err(|_| worker_closed())?;
        reply.await.map_err(|_| worker_closed())?
    }
}

/// An owned SQLite query response. Row fields borrow from this response.
#[derive(Debug)]
#[must_use]
pub struct AsyncSqliteResponse {
    bytes: Vec<u8>,
    columns: Vec<String>,
}

impl AsyncSqliteResponse {
    /// Column labels in SQL order, including when the result contains no rows.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Borrow the response using the shared Rowframe representation.
    pub fn response(&self) -> Response<'_> {
        Response::new(&self.bytes, FieldFormat::Binary.into())
    }

    /// Borrow the result rows in query order.
    pub fn rows(&self) -> Rows<'_> {
        self.response().rows()
    }

    /// Count the result rows without reading their fields.
    pub fn row_count(&self) -> usize {
        self.response().row_count()
    }
}

impl RowSource for AsyncSqliteResponse {
    fn rows(&self) -> Rows<'_> {
        AsyncSqliteResponse::rows(self)
    }
}

/// Change count and last insert row ID from the same SQLite execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AsyncSqliteExecution {
    rows_affected: u64,
    last_insert_rowid: i64,
}

impl AsyncSqliteExecution {
    /// The direct changes reported for the execution.
    pub fn rows_affected(&self) -> u64 {
        self.rows_affected
    }

    /// The connection's last inserted row ID after this execution.
    pub fn last_insert_rowid(&self) -> i64 {
        self.last_insert_rowid
    }
}

/// An exclusive SQLite transaction or nested savepoint.
///
/// Finish with `commit` or `rollback`. Dropping an unfinished guard queues a
/// rollback before the next command can use the connection. Use the guard
/// methods for transaction control so it can track nested savepoints.
#[derive(Debug)]
#[must_use]
pub struct AsyncSqliteTransaction<'conn> {
    connection: &'conn mut AsyncSqliteConnection,
    id: u64,
    finished: bool,
}

impl AsyncSqliteTransaction<'_> {
    /// Create a nested savepoint that exclusively borrows this transaction.
    pub async fn begin(&mut self) -> Result<AsyncSqliteTransaction<'_>, Error> {
        self.connection
            .start_transaction(TransactionMode::Savepoint { parent: self.id })
            .await
    }

    /// Commit the transaction or release its savepoint.
    pub async fn commit(mut self) -> Result<(), Error> {
        let id = self.id;
        self.connection
            .call(move |worker| worker.finish_transaction(id, true))
            .await?;
        self.finished = true;
        Ok(())
    }

    /// Roll back the transaction or undo changes since its savepoint.
    pub async fn rollback(mut self) -> Result<(), Error> {
        let id = self.id;
        self.connection
            .call(move |worker| worker.finish_transaction(id, false))
            .await?;
        self.finished = true;
        Ok(())
    }
}

impl Deref for AsyncSqliteTransaction<'_> {
    type Target = AsyncSqliteConnection;

    fn deref(&self) -> &Self::Target {
        self.connection
    }
}

impl DerefMut for AsyncSqliteTransaction<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.connection
    }
}

impl Drop for AsyncSqliteTransaction<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let id = self.id;
        let _ = self.connection.commands.send(Box::new(move |worker| {
            if worker.transactions.last() == Some(&id)
                && worker.finish_transaction(id, false).is_err()
            {
                worker.usable = false;
            }
        }));
    }
}

#[derive(Clone, Copy)]
enum TransactionMode {
    Deferred,
    Immediate,
    Savepoint { parent: u64 },
}

struct Worker<'buffer> {
    connection: SqliteConnection<'buffer>,
    transactions: Vec<u64>,
    usable: bool,
}

impl Worker<'_> {
    fn run(&mut self, mut pending: mpsc::UnboundedReceiver<Command>) {
        while let Some(command) = pending.blocking_recv() {
            command(self);
            if !self.usable {
                break;
            }
        }
    }

    fn start_transaction(&mut self, id: u64, mode: TransactionMode) -> Result<(), Error> {
        let autocommit = self.connection.is_autocommit();
        if autocommit {
            self.transactions.clear();
        }
        let managed_parent = self.transactions.last().copied();
        let sql = match mode {
            TransactionMode::Deferred if autocommit => Cow::Borrowed("BEGIN"),
            TransactionMode::Immediate if autocommit => Cow::Borrowed("BEGIN IMMEDIATE"),
            TransactionMode::Deferred if managed_parent.is_some() => {
                Cow::Owned(format!("SAVEPOINT rowframe_{id}"))
            }
            TransactionMode::Savepoint { parent } if managed_parent == Some(parent) => {
                Cow::Owned(format!("SAVEPOINT rowframe_{id}"))
            }
            TransactionMode::Savepoint { .. } => {
                return Err(Error::InvalidInput("SQLite parent transaction has ended"));
            }
            _ => return Err(Error::InvalidInput("SQLite transaction is already open")),
        };
        self.connection.batch_execute(&sql)?;
        self.transactions.push(id);
        Ok(())
    }

    fn finish_transaction(&mut self, id: u64, commit: bool) -> Result<(), Error> {
        if self.transactions.last() != Some(&id) {
            return Err(Error::InvalidInput(
                "SQLite transaction is no longer active",
            ));
        }
        if self.connection.is_autocommit() {
            self.transactions.clear();
            return if commit {
                Err(Error::InvalidInput(
                    "SQLite transaction already rolled back",
                ))
            } else {
                Ok(())
            };
        }

        if self.transactions.len() == 1 {
            let sql = if commit { "COMMIT" } else { "ROLLBACK" };
            self.connection.batch_execute(sql)?;
        } else {
            if !commit {
                self.connection
                    .batch_execute(&format!("ROLLBACK TO SAVEPOINT rowframe_{id}"))?;
            }
            self.connection
                .batch_execute(&format!("RELEASE SAVEPOINT rowframe_{id}"))?;
        }
        self.transactions.pop();
        Ok(())
    }
}

enum OwnedValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl ToSql for OwnedValue {
    fn to_sql(&self) -> Value<'_> {
        match self {
            Self::Null => Value::Null,
            Self::Integer(value) => Value::Integer(*value),
            Self::Real(value) => Value::Real(*value),
            Self::Text(value) => Value::Text(value),
            Self::Blob(value) => Value::Blob(value),
        }
    }
}

fn own_params(params: &[&(dyn ToSql + Sync)]) -> Vec<OwnedValue> {
    params
        .iter()
        .map(|param| match param.to_sql() {
            Value::Null => OwnedValue::Null,
            Value::Integer(value) => OwnedValue::Integer(value),
            Value::Real(value) => OwnedValue::Real(value),
            Value::Text(value) => OwnedValue::Text(value.to_owned()),
            Value::Blob(value) => OwnedValue::Blob(value.to_vec()),
        })
        .collect()
}

fn parameter_refs(params: &[impl ToSql]) -> Vec<&dyn ToSql> {
    params.iter().map(|param| param as &dyn ToSql).collect()
}

fn worker_closed() -> Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "SQLite worker is closed").into()
}

#[cfg(test)]
mod tests {
    use std::future::{Future, poll_fn};
    use std::num::NonZeroUsize;
    use std::task::Poll;

    use super::*;
    use crate::sqlite::AsyncSqlitePool;

    #[test]
    fn cancelled_begin_rolls_back_after_sqlite_opens_the_transaction() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let mut connection = AsyncSqliteConnection::open(":memory:").await.unwrap();
                let commands = connection.commands.clone();
                let (release, paused) = std::sync::mpsc::channel();
                commands
                    .send(Box::new(move |_| paused.recv().unwrap()))
                    .unwrap();

                let mut begin = Box::pin(connection.begin());
                poll_fn(|cx| {
                    assert!(begin.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;

                // Observe SQLite processing BEGIN but do not poll the caller
                // again to retrieve the active transaction.
                let (observed, status) = oneshot::channel();
                commands
                    .send(Box::new(move |worker| {
                        observed.send(worker.connection.is_autocommit()).unwrap();
                    }))
                    .unwrap();
                release.send(()).unwrap();
                assert!(!status.await.unwrap());
                drop(begin);

                assert!(connection.is_autocommit().await.unwrap());
            });
    }

    #[test]
    fn cancelled_checkout_keeps_the_same_in_memory_database() {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let pool = AsyncSqlitePool::new(NonZeroUsize::MIN, || {
                    AsyncSqliteConnection::open(":memory:")
                })
                .unwrap();
                let mut connection = pool.acquire().await.unwrap();
                connection
                    .batch_execute("CREATE TABLE records(id); INSERT INTO records VALUES (42)")
                    .await
                    .unwrap();
                let (release, paused) = std::sync::mpsc::channel();
                connection
                    .commands
                    .send(Box::new(move |_| paused.recv().unwrap()))
                    .unwrap();
                drop(connection);

                let mut checkout = Box::pin(pool.acquire());
                poll_fn(|cx| {
                    assert!(checkout.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                })
                .await;
                drop(checkout);
                release.send(()).unwrap();

                let mut connection = pool.acquire().await.unwrap();
                assert_eq!(
                    connection
                        .query_scalar::<i64>("SELECT id FROM records", &[])
                        .await
                        .unwrap(),
                    42
                );
            });
    }
}
