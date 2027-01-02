//! `WalletIndexStore` on the `wallet_index` model, served exclusively by
//! [`ServerStores`]. A settle and a restart write on the `leg`, `transaction`
//! and `transaction_index` models too.

use base::{Decimal, Holding, IndexState, IntoIndex, Network, WalletIndex, WalletIndexStore};

use super::{ServerStores, Stores};
use crate::models::{
    Leg,
    leg::{self, Legs},
    organization::OrgId,
    transaction,
    transaction_index::Why,
    wallet_index::{self, WalletIndexId},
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
        _network: &Network,
        _from: u64,
        _through: Option<u64>,
    ) -> ::error::Result<Option<u64>> {
        error::bail!(
            Internal,
            "wallet indexes are read only through the server container"
        )
    }

    async fn find_all(&self, _network: &Network) -> ::error::Result<Vec<WalletIndex>> {
        error::bail!(
            Internal,
            "wallet indexes are read only through the server container"
        )
    }

    async fn find_behind(
        &self,
        _network: &Network,
        _below: u64,
        _limit: usize,
    ) -> ::error::Result<Vec<WalletIndex>> {
        error::bail!(
            Internal,
            "wallet indexes are read only through the server container"
        )
    }

    async fn move_start(&self, _index: &WalletIndex, _start: u64) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "wallet indexes are updated only through the server container"
        )
    }

    async fn set_state(
        &self,
        _index: &WalletIndex,
        _state: IndexState,
        _reason: Option<&str>,
    ) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "wallet indexes are updated only through the server container"
        )
    }

    async fn settle(
        &self,
        _index: &WalletIndex,
        _below: u64,
        _holding: &Holding,
    ) -> ::error::Result<bool> {
        error::bail!(
            Internal,
            "wallet indexes are settled only through the server container"
        )
    }

    async fn restart(&self, _index: &WalletIndex, _birthday: u64) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "wallet indexes are restarted only through the server container"
        )
    }
}

#[async_trait::async_trait]
impl WalletIndexStore for ServerStores {
    async fn insert(&self, _index: &dyn IntoIndex<WalletIndex>) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "wallet indexes must be inserted with an explicit organization"
        )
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
            wallet_index::db::get_next_all(c, network, from, through).await
        })
        .await?;
        Ok(next.map(u64::try_from).transpose()?)
    }

    async fn find_all(&self, network: &Network) -> ::error::Result<Vec<WalletIndex>> {
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::find_all_orgs(c, network).await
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
            wallet_index::db::find_behind_all(c, network, below, limit).await
        })
        .await
    }

    async fn move_start(&self, index: &WalletIndex, start: u64) -> ::error::Result<()> {
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::move_start_all(c, index, start).await
        })
        .await
    }

    async fn set_state(
        &self,
        index: &WalletIndex,
        state: IndexState,
        reason: Option<&str>,
    ) -> ::error::Result<()> {
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::update_state_all(c, index, state, reason).await
        })
        .await?;
        Ok(())
    }

    /// Settles every organization's indexing row for `(address, asset)` whose
    /// next position is strictly below `below` (the chain's read line, capped
    /// at `holding.position + 1`) from one chain balance read, in deterministic
    /// `OrgId` order in one transaction, emitting `index.settle.*` inside each
    /// organization's span. Never pulls in organizations already at or above
    /// the read line.
    async fn settle(
        &self,
        index: &WalletIndex,
        below: u64,
        holding: &Holding,
    ) -> ::error::Result<bool> {
        let mut conn = self.db.conn().await?;
        let settled: Vec<(OrgId, Decimal, Decimal)> = dsql::begin(&mut conn, async |tx| {
            let id = WalletIndexId::of(&index.address, &index.asset)?;
            let position = i64::try_from(holding.position)?;
            let line = i64::try_from(below).unwrap_or(i64::MAX);
            let ceiling = line.min(position.saturating_add(1));
            let orgs = wallet_index::db::find_behind_orgs(tx, &id, ceiling).await?;
            let mut done = Vec::with_capacity(orgs.len());
            for (org, _) in orgs {
                let stored = leg::db::get_total(tx, &org, &id, position).await?;
                let amount = &holding.amount - &stored;
                if amount != Decimal::zero() {
                    let adjustment = Leg::adjustment(position, &id, 0, &amount)?;
                    if leg::db::is_kept(tx, &org, &adjustment.id).await? {
                        continue;
                    }
                    leg::db::append(tx, &org, &mut Legs::from(vec![adjustment]), position).await?;
                }
                wallet_index::db::settle(tx, &org, &id, position).await?;
                done.push((org, stored, amount));
            }
            Ok::<_, error::Error>(done)
        })
        .await?;
        if settled.is_empty() {
            return Ok(false);
        }
        let (wallet, asset) = (index.address.value.as_str(), index.asset.id.as_str());
        let (position, chain_balance) = (holding.position, &holding.amount);
        for (org, stored_total, adjustment) in settled {
            let span = tracing::info_span!("org", %org);
            span.in_scope(|| {
                if adjustment == Decimal::zero() {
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
            });
        }
        Ok(true)
    }

    /// Restarts every organization's lagging indexing row for `(address, asset)`
    /// below `birthday` (a jump), archiving and writing off each organization's
    /// unspent coins using its own `indexed_at` and forgetting its pending
    /// sends in one transaction.
    async fn restart(&self, index: &WalletIndex, birthday: u64) -> ::error::Result<()> {
        let mut conn = self.db.conn().await?;
        dsql::begin(&mut conn, async |tx| {
            let id = WalletIndexId::of(&index.address, &index.asset)?;
            let line = i64::try_from(birthday)?;
            let orgs = wallet_index::db::find_behind_orgs(tx, &id, line).await?;
            for (org, indexed_at) in orgs {
                if let Some(at) = indexed_at.map(u64::try_from).transpose()? {
                    wallets::write_off(tx, &org, &id, at, birthday).await?;
                }
                wallet_index::db::restart(tx, &org, &id, birthday).await?;
                let sent = transaction::db::find_sent(tx, &org, &id).await?;
                transactions::forget(tx, &org, &sent, Why::Jump).await?;
            }
            Ok::<_, error::Error>(())
        })
        .await
    }
}
