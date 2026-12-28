//! Wallet indexes over the `leg` model: what an index's legs become when it
//! changes; each model writes its own table, the order lives here.

use base::Decimal;
use dsql::Conn;

use crate::models::{
    Leg,
    leg::{self, Legs},
    organization::OrgId,
    wallet_index::WalletIndexId,
};

/// Archives at `birthday`, the jump line, the coins index `id` of `org` still shows
/// unspent below it, and writes them off at `at`, the position it is
/// indexed through, or at its last leg below the line when that is above (a
/// send kept while it was paused): one adjustment (leg 1) of −Σ them, which
/// lowers its total only. None: nothing. In one transaction (the
/// caller's, when in one).
///
/// # Errors
///
/// When a value does not fit or decode, or a write fails.
pub(crate) async fn write_off(
    conn: &mut Conn,
    org: &OrgId,
    id: &WalletIndexId,
    at: u64,
    birthday: u64,
) -> error::Result<()> {
    dsql::begin(conn, async |conn| {
        let line = i64::try_from(birthday)?;
        let Some(archived) = leg::db::archive(conn, org, id, line).await? else {
            return Ok(());
        };
        let last = leg::db::get_last_position(conn, org, id, line).await?;
        let position = i64::try_from(at)?.max(last.unwrap_or(i64::MIN));
        let adjustment = Leg::adjustment(position, id, 1, &(Decimal::zero() - archived))?;
        leg::db::append(conn, org, &mut Legs::from(vec![adjustment]), position).await
    })
    .await
}
