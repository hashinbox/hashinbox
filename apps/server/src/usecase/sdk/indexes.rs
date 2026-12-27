//! `WalletIndexStore` on the `wallet_index` model; an index is kept for a
//! wallet that is kept already. A settle and a restart write on the `leg`, `transaction` and
//! `transaction_index` models too.

use base::{Holding, IndexState, IntoIndex, Network, WalletIndex, WalletIndexStore};

use super::Stores;
use crate::models::{
    Leg,
    leg::{self, Legs},
    transaction,
    transaction_index::Why,
    wallet_index,
    wallet_index::WalletIndexId,
};
use crate::usecase::indexes::{transaction as transactions, wallet as wallets};

#[async_trait::async_trait]
impl WalletIndexStore for Stores {
    /// The index first (the chain's reads), then one write: the index, of a
    /// wallet kept already (none: refused by its foreign key).
    async fn insert(&self, index: &dyn IntoIndex<WalletIndex>) -> ::error::Result<()> {
        let index = index.index().await?;
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::insert(c, &self.org, &index).await
        })
        .await
    }

    async fn find_next(
        &self,
        network: &Network,
        from: u64,
        through: Option<u64>,
    ) -> ::error::Result<Option<u64>> {
        let from = i64::try_from(from)?;
        // Above the database's range bounds nothing.
        let through = through.map(|through| i64::try_from(through).unwrap_or(i64::MAX));
        let next = dsql::with_conn(&self.db, async |c| {
            wallet_index::db::get_next(c, &self.org, network, from, through).await
        })
        .await?;
        Ok(next.map(u64::try_from).transpose()?)
    }

    async fn find_all(&self, network: &Network) -> ::error::Result<Vec<WalletIndex>> {
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::find_all(c, &self.org, network).await
        })
        .await
    }

    async fn find_behind(
        &self,
        network: &Network,
        below: u64,
        limit: usize,
    ) -> ::error::Result<Vec<WalletIndex>> {
        // Above the database's range: every index is below it; take them all.
        let below = i64::try_from(below).unwrap_or(i64::MAX);
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::find_behind(c, &self.org, network, below, limit).await
        })
        .await
    }

    async fn move_start(&self, index: &WalletIndex, start: u64) -> ::error::Result<()> {
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::move_start(c, &self.org, index, start).await
        })
        .await
    }

    async fn set_state(
        &self,
        index: &WalletIndex,
        state: IndexState,
        reason: Option<&str>,
    ) -> ::error::Result<()> {
        let (address, asset) = (&index.address, Some(index.asset.id.as_str()));
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::update_state(c, &self.org, address, asset, state, reason).await
        })
        .await?;
        Ok(())
    }
    /// One write, no block kept: the adjustment at `S` (already kept:
    /// `false`; none when it would be zero), the index continuing from
    /// `S + 1`. Its pending sends stay: each one's transaction index settles
    /// itself. Once written, logged (`wallet asset position stored_total
    /// chain_balance adjustment`) as `index.settle.unchanged` (debug) or, when the balance
    /// was adjusted, `index.settle.adjusted` (warn).
    async fn settle(&self, index: &WalletIndex, holding: &Holding) -> ::error::Result<bool> {
        let mut conn = self.db.conn().await?;
        let settled = dsql::begin(&mut conn, async |tx| {
            let id = WalletIndexId::of(&index.address, &index.asset)?;
            let position = i64::try_from(holding.position)?;
            let stored = leg::db::get_total(tx, &self.org, &id, position).await?;
            let amount = &holding.amount - &stored;
            if amount != base::Decimal::zero() {
                let adjustment = Leg::adjustment(position, &id, 0, &amount)?;
                if leg::db::is_kept(tx, &self.org, &adjustment.id).await? {
                    return Ok::<_, error::Error>(None);
                }
                leg::db::append(tx, &self.org, &mut Legs::from(vec![adjustment]), position).await?;
            }
            wallet_index::db::settle(tx, &self.org, &id, position).await?;
            Ok(Some((stored, amount)))
        });
        let Some((stored_total, adjustment)) = settled.await? else {
            return Ok(false);
        };
        let (wallet, asset) = (index.address.value.as_str(), index.asset.id.as_str());
        let (position, chain_balance) = (holding.position, &holding.amount);
        if adjustment == base::Decimal::zero() {
            tracing::debug!(
                target: crate::events::INDEX_SETTLE_UNCHANGED,
                wallet, asset, position,
                stored_total = %stored_total, chain_balance = %chain_balance, adjustment = %adjustment
            );
        } else {
            tracing::warn!(
                target: crate::events::INDEX_SETTLE_ADJUSTED,
                wallet, asset, position,
                stored_total = %stored_total, chain_balance = %chain_balance, adjustment = %adjustment
            );
        }
        Ok(true)
    }

    /// One write: the coins the index still shows unspent archived and
    /// written off ([`wallets::write_off`]), the index restarted, its pending sends
    /// forgotten (`jump`).
    async fn restart(&self, index: &WalletIndex, birthday: u64) -> ::error::Result<()> {
        let mut conn = self.db.conn().await?;
        dsql::begin(&mut conn, async |tx| {
            let id = WalletIndexId::of(&index.address, &index.asset)?;
            if let Some(at) = index.progress.indexed_at {
                wallets::write_off(tx, &self.org, &id, at, birthday).await?;
            }
            wallet_index::db::restart(tx, &self.org, &id, birthday).await?;
            let sent = transaction::db::find_sent(tx, &self.org, &id).await?;
            transactions::forget(tx, &self.org, &sent, Why::Jump).await?;
            Ok::<_, error::Error>(())
        })
        .await
    }
}
