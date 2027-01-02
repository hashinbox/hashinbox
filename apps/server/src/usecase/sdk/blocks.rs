//! `base::BlockStore` on the `block`, `wallet_index`, `transaction_index`
//! and `leg` models, served exclusively by [`ServerStores`].

use error::ResultExt as _;

use base::{BlockHeader, BlockStore, Blocks, Kept, Network};

use super::ServerStores;
use crate::{models::block, usecase::blocks};

/// Placeholder [`BlockStore`] for organization TX containers, which never run
/// an indexer.
pub(super) struct NoBlocks;

#[async_trait::async_trait]
impl BlockStore for NoBlocks {
    async fn insert(&self, _blocks: &Blocks) -> ::error::Result<Kept> {
        error::bail!(
            Internal,
            "blocks are indexed only through the server container"
        )
    }

    async fn find_last(&self, _network: &Network) -> ::error::Result<Option<BlockHeader>> {
        error::bail!(
            Internal,
            "blocks are indexed only through the server container"
        )
    }

    async fn delete(&self, _network: &Network, _from: u64) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "blocks are indexed only through the server container"
        )
    }
}

#[async_trait::async_trait]
impl BlockStore for ServerStores {
    /// One write ([`blocks::keep`]); once committed, block-level events stay
    /// server-owned (`org_id = NULL`) while each kept leg (`index.leg`) and
    /// found transaction (`index.found`) is logged inside an `org` span for
    /// its organization.
    async fn insert(&self, blocks: &Blocks) -> ::error::Result<Kept> {
        let kept = dsql::with_conn(&self.db, async |c| {
            blocks::keep(c, blocks, &self.candles).await
        })
        .await?;
        let mut summary = Kept::default();
        for block in &kept {
            let (position, transactions, matched, legs) = (
                block.position,
                block.transactions,
                block.matched,
                block.legs,
            );
            if matched > 0 {
                tracing::info!(
                    target: crate::events::INDEX_BLOCK_MATCHED,
                    position, transactions, matched, legs
                );
            } else {
                tracing::debug!(
                    target: crate::events::INDEX_BLOCK_UNMATCHED,
                    position, transactions, matched, legs
                );
            }
            for (org, org_kept) in &block.per_org {
                let span = tracing::info_span!("org", %org);
                span.in_scope(|| {
                    for leg in org_kept.legs.iter() {
                        let txid = leg.transaction.as_ref().map_or("-", |id| id.txid.as_str());
                        let total = leg.total.as_ref().map(ToString::to_string);
                        let total = total.as_deref().unwrap_or("-");
                        tracing::info!(
                            target: crate::events::INDEX_LEG,
                            wallet = %leg.address, asset = %leg.asset, kind = leg.kind_name(),
                            amount = %leg.amount, txid, position, total
                        );
                    }
                    for (txid, reverted) in &org_kept.found {
                        let (txid, reverted) = (txid.as_str(), *reverted);
                        tracing::info!(
                            target: crate::events::INDEX_FOUND,
                            txid, position, reverted
                        );
                    }
                });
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
        let from = i64::try_from(from)?;
        dsql::with_conn(&self.db, async |c| {
            blocks::delete_from(c, network, from).await
        })
        .await
    }
}
