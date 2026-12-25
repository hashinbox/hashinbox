//! `base::BlockStore` on the `block`, `wallet_index`, `transaction_index`
//! and `leg` models.

use std::collections::{BTreeMap, BTreeSet};

use error::ResultExt as _;

use base::{BlockHeader, BlockStore, Blocks, Kept, Network};

use super::Stores;
use crate::models::{block, int, organization::OrgId, wallet};
use crate::usecase::blocks;

/// The organization keeping each wallet a leg of `kept` is of, by wallet id:
/// what the legs' events name, so each is its organization's to read. Read
/// on `conn` once the blocks are kept, outside their write (the write's own
/// connection, so none is waited for), and only when a block kept a leg. A
/// failed read names none: the blocks are kept all the same, and their
/// legs' entries are the server's own.
async fn owners(conn: &mut dsql::Conn, kept: &[blocks::Kept]) -> BTreeMap<String, OrgId> {
    let legs = kept.iter().flat_map(|block| block.legs.iter());
    let wallets: BTreeSet<&str> = legs
        .map(|leg| leg.wallet_index_id.wallet.as_ref())
        .collect();
    if wallets.is_empty() {
        return BTreeMap::new();
    }
    let found = wallet::db::find_orgs(conn, &wallets).await;
    found.unwrap_or_default()
}

#[async_trait::async_trait]
impl BlockStore for Stores {
    /// One write ([`blocks::keep`]); once it commits, each block is logged
    /// as `index.block.unmatched` (debug) or `index.block.matched` (info)
    /// (`position transactions matched legs`), each leg kept as `index.leg`
    /// (`wallet asset kind amount txid position total`, and `org`, its
    /// wallet's organization ([`owners`]); info), and each
    /// watched transaction found as `index.found` (`txid position
    /// reverted`, info).
    async fn insert(&self, blocks: &Blocks) -> ::error::Result<Kept> {
        let (kept, owners) = dsql::with_conn(&self.db, async |c| {
            let kept = blocks::keep(c, blocks, &self.candles).await?;
            let owners = owners(c, &kept).await;
            Ok::<_, ::error::Error>((kept, owners))
        })
        .await?;
        let mut summary = Kept::default();
        for block in &kept {
            let (position, transactions, matched) =
                (block.position, block.transactions, block.matched);
            let legs = block.legs.len();
            if matched > 0 {
                tracing::info!(target: crate::events::INDEX_BLOCK_MATCHED, position, transactions, matched, legs);
            } else {
                tracing::debug!(target: crate::events::INDEX_BLOCK_UNMATCHED, position, transactions, matched, legs);
            }
            for leg in block.legs.iter() {
                let txid = leg.transaction.as_ref().map_or("-", |id| id.txid.as_str());
                let total = leg.total.as_ref().map(ToString::to_string);
                let total = total.as_deref().unwrap_or("-");
                let owner = owners.get::<str>(leg.wallet_index_id.wallet.as_ref());
                let org = owner.map(OrgId::as_str);
                tracing::info!(
                    target: crate::events::INDEX_LEG,
                    org, wallet = %leg.address, asset = %leg.asset, kind = leg.kind_name(),
                    amount = %leg.amount, txid, position, total
                );
            }
            for (txid, reverted) in &block.found {
                let (txid, reverted) = (txid.as_str(), *reverted);
                tracing::info!(target: crate::events::INDEX_FOUND, txid, position, reverted);
            }
            summary.matched += matched as u64;
            summary.legs += legs as u64;
        }
        Ok(summary)
    }

    async fn find_last(&self, network: &Network) -> ::error::Result<Option<BlockHeader>> {
        dsql::with_conn(&self.db, async |c| {
            block::db::get_below(c, network, i64::MAX).await.optional()
        })
        .await?
        .map(|block| BlockHeader::try_from(&block))
        .transpose()
    }

    async fn delete(&self, network: &Network, from: u64) -> ::error::Result<()> {
        let from = int(from)?;
        dsql::with_conn(&self.db, async |c| {
            blocks::delete_from(c, network, from).await
        })
        .await
    }
}
