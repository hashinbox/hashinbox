//! A payment's rows as its broadcast job writes them, over the
//! `transaction` and `transaction_index` models: [`record`], [`replace`] (a
//! bump) and [`restore`] (its undoing), and [`forget`], the one way a
//! pending transaction goes.

use base::TransactionIndex;
use dsql::Conn;
use error::Wrap as _;

use crate::models::{
    organization::OrgId,
    transaction::{self, Transaction, TransactionId},
    transaction_index::{self, Why},
};

/// Records `pending` in `org`, not yet sent, watched by `index`, in the caller's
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
    conn: &mut Conn,
    org: &OrgId,
    pending: &mut Transaction,
    index: &TransactionIndex,
) -> error::Result<()> {
    dsql::begin(conn, async |conn| {
        transaction::db::insert_pending(
            conn,
            org,
            pending,
            i64::try_from(tasks::now()).wrap(error::Kind::Internal)?,
        )
        .await?;
        transaction_index::db::insert(conn, org, index).await
    })
    .await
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
    conn: &mut Conn,
    org: &OrgId,
    current: &TransactionId,
    next: &mut Transaction,
    index: &TransactionIndex,
) -> error::Result<()> {
    dsql::begin(conn, async |conn| {
        forget(conn, org, &[current], Why::Replaced).await?;
        record(conn, org, next, index).await
    })
    .await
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
    conn: &mut Conn,
    org: &OrgId,
    current: &mut Transaction,
    next: &TransactionId,
) -> error::Result<()> {
    dsql::begin(conn, async |conn| {
        forget(conn, org, &[next], Why::Refused).await?;
        transaction_index::db::delete(conn, org, next).await?;
        // Kept before: its `broadcasted_at` stays.
        transaction::db::insert_pending(
            conn,
            org,
            current,
            i64::try_from(tasks::now()).wrap(error::Kind::Internal)?,
        )
        .await
    })
    .await
}

/// Forgets the pending transactions `ids` of `org` for `why`, a mined one kept: each
/// is deleted with its legs, freeing what it held; its transaction index is
/// given up (`no_data`, `why`), so its broadcast job learns, unless it was
/// replaced: that one may still land. How many. In one transaction (the
/// caller's, when in one).
///
/// # Errors
///
/// When a write fails.
pub(crate) async fn forget(
    conn: &mut Conn,
    org: &OrgId,
    ids: &[impl AsRef<str>],
    why: Why,
) -> error::Result<usize> {
    dsql::begin(conn, async |conn| {
        let gone = transaction::db::delete_pending(conn, org, ids).await?;
        if why != Why::Replaced {
            transaction_index::db::give_up(conn, org, &gone, why.as_str()).await?;
        }
        Ok(gone.len())
    })
    .await
}
