//! [`begin`] and [`read`]: one transaction on a connection, or the one it is
//! already in.

use diesel::QueryResult;
use diesel_async::{AsyncConnection, TransactionManager};

use crate::Conn;

/// The connection's own transaction manager.
type Manager = <Conn as AsyncConnection>::TransactionManager;

/// How a write starts: SQLite takes the write lock at once, so a write
/// never fails to upgrade a read lock midway; Postgres uses read committed.
#[cfg(feature = "sqlite")]
const WRITE: &str = "BEGIN IMMEDIATE";
#[cfg(feature = "pg")]
const WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";

/// How a read starts: one snapshot. Postgres refuses a write in it.
#[cfg(feature = "sqlite")]
const READ: &str = "BEGIN";
#[cfg(feature = "pg")]
const READ: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// Runs `work` in one write transaction on `conn`: `Ok` commits, `Err`
/// rolls back. When `conn` is already in a transaction, `work` runs in it:
/// no savepoint, the outer one commits or rolls back all of it.
///
/// `work` must propagate database errors. On Postgres a statement error aborts
/// the transaction: swallowing it can make `COMMIT` roll back without reporting
/// another error.
///
/// Dropping `work` before commit can leave the transaction open. Return the
/// connection to its pool ([`crate::Pooled`]); recycling discards it rather than
/// lending the open transaction to another caller. Once commit has started,
/// cancellation has an unknown outcome: it does not prove the write rolled back.
///
/// # Errors
///
/// `work`'s, or when the transaction does not start or commit.
pub async fn begin<T, E>(
    conn: &mut Conn,
    work: impl AsyncFnOnce(&mut Conn) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<diesel::result::Error>,
{
    run(conn, WRITE, work).await
}

/// Opens a fresh write and acquires `key` before any caller statement.
/// Never upgrades or reuses an ambient transaction (which may be read-only
/// or have taken other locks already). Compose inner work in `work` instead.
/// On SQLite the write itself already excludes every other writer.
///
/// # Errors
///
/// An ambient transaction, contention, a database error, or `work`'s error.
pub async fn locked<T>(
    conn: &mut Conn,
    key: i64,
    work: impl AsyncFnOnce(&mut Conn) -> error::Result<T>,
) -> error::Result<T> {
    error::ensure!(
        !in_transaction(conn)?,
        FailedPrecondition,
        "locked write needs a fresh transaction"
    );
    begin(conn, async |tx| {
        #[cfg(feature = "pg")]
        acquire(tx, key).await?;
        #[cfg(feature = "sqlite")]
        let _ = key;
        work(tx).await
    })
    .await
}

#[cfg(feature = "pg")]
async fn acquire(conn: &mut Conn, key: i64) -> error::Result<()> {
    use diesel::sql_types::BigInt;
    use diesel_async::RunQueryDsl as _;

    crate::batch(conn, "SET LOCAL lock_timeout = '5s'").await?;
    // This statement can only contend for the requested advisory key. Treat
    // a DB rejection here as retryable, preserving the underlying PG error.
    diesel::sql_query("SELECT pg_advisory_xact_lock($1)")
        .bind::<BigInt, _>(key)
        .execute(conn)
        .await
        .map_err(|e| {
            error::Error::new(
                error::Kind::Unavailable,
                "could not acquire accounting lock",
            )
            .caused_by(e)
        })?;
    Ok(())
}

/// Runs `work` in one read transaction (one snapshot) on `conn`, or reuses the
/// existing transaction without changing its isolation, as [`begin`].
/// A [`begin`] inside it passes through:
/// on SQLite the write then takes the lock midway and may fail busy; start
/// with [`begin`] when the work writes.
///
/// # Errors
///
/// `work`'s, or when the transaction does not start or commit.
pub async fn read<T, E>(
    conn: &mut Conn,
    work: impl AsyncFnOnce(&mut Conn) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<diesel::result::Error>,
{
    run(conn, READ, work).await
}

/// Whether `conn` is in a transaction.
///
/// # Errors
///
/// When its transaction state is broken.
pub fn in_transaction(conn: &mut Conn) -> QueryResult<bool> {
    let status = Manager::transaction_manager_status_mut(conn);
    Ok(status.transaction_depth()?.is_some())
}

/// Starts a transaction on `conn` with `sql`, on SQLite's blocking pool.
#[cfg(feature = "sqlite")]
async fn start(conn: &mut Conn, sql: &'static str) -> QueryResult<()> {
    conn.spawn_blocking(move |raw| {
        diesel::connection::AnsiTransactionManager::begin_transaction_sql(raw, sql)
    })
    .await
}

/// Starts a transaction on `conn` with `sql`.
#[cfg(feature = "pg")]
async fn start(conn: &mut Conn, sql: &'static str) -> QueryResult<()> {
    diesel_async::AnsiTransactionManager::begin_transaction_sql(conn, sql).await
}

async fn run<T, E>(
    conn: &mut Conn,
    sql: &'static str,
    work: impl AsyncFnOnce(&mut Conn) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<diesel::result::Error>,
{
    if in_transaction(conn)? {
        return work(conn).await;
    }
    start(conn, sql).await?;
    let done = work(conn).await;
    let ended = match &done {
        Ok(_) => Manager::commit_transaction(conn).await,
        Err(_) => Manager::rollback_transaction(conn).await,
    };
    match (done, ended) {
        (Ok(value), Ok(())) => Ok(value),
        // Not committed: rolled back, so nothing stays half done.
        (Ok(_), Err(commit)) => {
            let _rolled_back = Manager::rollback_transaction(conn).await;
            Err(commit.into())
        }
        // The work's error is the answer; a failed rollback leaves the
        // connection broken, and the pool closes it.
        (Err(error), _) => Err(error),
    }
}
