//! A payment's rows as its broadcast job writes them, over the
//! `transaction` and `transaction_index` models: [`record`], [`replace`] (a
//! bump) and [`restore`] (its undoing), and [`forget`], the one way a
//! pending transaction goes.

use crate::usecase::accounting::Write;
use base::{Networked as _, TransactionIndex};
use error::Wrap as _;

use crate::models::{
    transaction::{self, Transaction, TransactionId},
    transaction_index::{self, Why},
};

/// Records `pending`, not yet sent, watched by `index`, in the caller's
/// write, `broadcasted_at` now (before its broadcast): its outgoing legs
/// hold the sender's funds and coins from now on. In one transaction (the
/// caller's, when in one).
///
/// # Errors
///
/// [`transaction::Refused`] when a sender's index is not kept, or cannot
/// spend what it takes beyond what is in flight (the write rolls back);
/// when a write fails.
pub(crate) async fn record(
    conn: &mut Write<'_>,
    pending: &mut Transaction,
    index: &TransactionIndex,
) -> error::Result<()> {
    conn.require(pending.network())?;
    conn.require(index.network())?;
    transaction::db::insert_pending(
        conn,
        pending,
        i64::try_from(tasks::now()).wrap(error::Kind::Internal)?,
    )
    .await?;
    transaction_index::db::insert(conn, index).await
}

/// Replaces pending `current` with `next`, watched by `index`, in the
/// caller's write: `current` forgotten (`replaced`) while its index watches
/// on, as either may land, then `next` recorded ([`record`]): the funds are
/// held once. In one transaction (the caller's, when in one).
///
/// # Errors
///
/// As [`record`].
pub(crate) async fn replace(
    conn: &mut Write<'_>,
    current: &TransactionId,
    next: &mut Transaction,
    index: &TransactionIndex,
) -> error::Result<()> {
    conn.require(&current.network)?;
    error::ensure!(
        forget(conn, &[current], Why::Replaced).await? == 1,
        Aborted,
        "payment no longer pending"
    );
    record(conn, next, index).await
}

/// Undoes [`replace`] in the caller's write, `next` refused by every node:
/// `next` forgotten (`refused`) and its index deleted; `current`, as it was
/// kept before, pending again. In one transaction (the caller's, when in
/// one).
///
/// # Errors
///
/// As [`record`].
pub(crate) async fn restore(
    conn: &mut Write<'_>,
    current: &mut Transaction,
    next: &TransactionId,
) -> error::Result<()> {
    conn.require(&next.network)?;
    conn.require(current.network())?;
    let old = transaction_index::db::get(conn, &current.id).await?;
    let replacement = transaction_index::db::get(conn, next).await?;
    error::ensure!(
        old.found.is_none()
            && old.progress.state != base::IndexState::NoData
            && replacement.found.is_none(),
        Aborted,
        "replacement tracking changed"
    );
    error::ensure!(
        forget(conn, &[next], Why::Refused).await? == 1,
        Aborted,
        "replacement no longer pending"
    );
    transaction_index::db::delete(conn, next).await?;
    // Kept before: its `broadcasted_at` stays.
    transaction::db::insert_pending(
        conn,
        current,
        i64::try_from(tasks::now()).wrap(error::Kind::Internal)?,
    )
    .await
}

/// Forgets the pending transactions `ids` for `why`, a mined one kept: each
/// is deleted with its legs, freeing what it held; its transaction index is
/// given up (`no_data`, `why`), so its broadcast job learns, unless it was
/// replaced: that one may still land. How many. In one transaction (the
/// caller's, when in one).
///
/// # Errors
///
/// When a write fails.
pub(crate) async fn forget(
    conn: &mut Write<'_>,
    ids: &[impl AsRef<str>],
    why: Why,
) -> error::Result<usize> {
    let gone = transaction::db::delete_pending(conn, ids).await?;
    if why != Why::Replaced {
        transaction_index::db::give_up(conn, &gone, why.as_str()).await?;
    }
    Ok(gone.len())
}
