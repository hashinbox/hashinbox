//! [`Chain`]: Ethereum blocks as `base` blocks, finalized by the node when
//! available, with confirmations as fallback before the first report.
//! Ethereum and BNB index steps, balance reads and sent-payment confirmation
//! query the finalized tag after reading the tip.

use std::sync::{Arc, Mutex, PoisonError};

use alloy_primitives::B256;
use base::{
    Addressed as _, Asset, Balances, Block, Blocks, Chained, Confirmed, Confirmer, Dated, Finality,
    FinalizedBlock, Holding, Line, Network, Networked, NotServed, Tips, TransactionId,
};
use error::{Context as _, Kind, Wrap as _, ensure};

use crate::{Address, Client, Tokens};

/// One Ethereum network read from its node. Position and height are both the
/// block number. Legs are of ether and of the allowlisted tokens only; ether a
/// contract moves internally is not seen (standard RPC records it nowhere).
pub struct Chain {
    rpc: Client,
    network: Network,
    tokens: Tokens,
    confirmations: u64,
    checkpoints: Checkpoints,
}

/// Standalone SDK readers keep their own checkpoint. Services use the
/// application's block store, including for the very first wallet read.
enum Checkpoints {
    Local(Mutex<Option<FinalizedBlock>>),
    Stored(Arc<dyn base::BlockStore>),
}

impl Chain {
    /// Reads over `rpc`, indexing `tokens`, with `confirmations` as the
    /// fallback finality depth.
    #[must_use]
    pub fn new(rpc: Client, tokens: Tokens, confirmations: u64) -> Self {
        let network = rpc.network().into();
        Self {
            rpc,
            network,
            tokens,
            confirmations,
            checkpoints: Checkpoints::Local(Mutex::default()),
        }
    }

    pub(crate) fn with_store(mut self, store: Arc<dyn base::BlockStore>) -> Self {
        self.checkpoints = Checkpoints::Stored(store);
        self
    }

    async fn checkpoint(&self) -> error::Result<Option<FinalizedBlock>> {
        match &self.checkpoints {
            Checkpoints::Local(last) => {
                Ok(last.lock().unwrap_or_else(PoisonError::into_inner).clone())
            }
            Checkpoints::Stored(store) => store.finalized(&self.network).await,
        }
    }
}

impl Networked for Chain {
    fn network(&self) -> &Network {
        &self.network
    }
}

#[async_trait::async_trait]
impl Chained for Chain {
    async fn tips(&self) -> error::Result<Tips> {
        self.rpc.tips().await
    }

    fn confirmations(&self) -> u64 {
        self.confirmations
    }

    async fn finality(&self, tips: Tips) -> error::Result<Finality> {
        let previous = self.checkpoint().await?;
        let report = self.rpc.finalized(previous.as_ref()).await?;
        // A null or lagging tag may reuse only the block verified in this
        // same RPC batch. A divergent chain must never inherit its height.
        if let Some(old) = &previous {
            ensure!(
                old.position <= tips.position,
                Unavailable,
                "tip behind finalized block"
            );
            if report
                .as_ref()
                .is_none_or(|new| new.position < old.position)
            {
                return Ok(Finality::Reported(old.clone()));
            }
        }
        let Some(next) = report else {
            // A concurrent wallet may have saved the first report while
            // this node was answering. Retry to verify that block first.
            ensure!(
                self.checkpoint().await?.is_none(),
                Aborted,
                "finalized block changed, retry"
            );
            return Ok(Finality::Depth(tips.confirmed(self.confirmations)));
        };
        ensure!(
            next.position <= tips.position,
            Unavailable,
            "finalized block above tip"
        );
        if let Some(old) = &previous
            && next.position == old.position
        {
            ensure!(next == *old, Unavailable, "conflicting finalized block");
            return Ok(Finality::Reported(next));
        }
        match &self.checkpoints {
            Checkpoints::Stored(store) => {
                store
                    .finalize(&self.network, previous.as_ref(), &next)
                    .await?;
            }
            Checkpoints::Local(last) => {
                let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
                if last.as_ref() != Some(&next) {
                    ensure!(*last == previous, Aborted, "finalized block changed, retry");
                    *last = Some(next.clone());
                }
            }
        }
        Ok(Finality::Reported(next))
    }

    /// Ethereum skips no height: a block the node does not hold yet is an
    /// error, not `None`.
    async fn block(&self, position: u64) -> error::Result<Option<Block>> {
        let block = self.blocks(position, position).await?.first().cloned();
        ensure!(
            block.is_some(),
            OutOfRange,
            reason = "not_yet",
            "Ethereum block {position} is not available yet"
        );
        Ok(block)
    }

    async fn blocks(&self, start: u64, end: u64) -> error::Result<Blocks> {
        let (blocks, missing) = self.rpc.read_blocks(start, end, &self.tokens).await?;
        if let Some(position) = missing {
            let confirmed = self.finality(self.tips().await?).await?;
            ensure!(position > confirmed.position(), NotServed { position });
        }
        Ok(blocks)
    }

    /// The block after the confirmed one: an index behind it settles at the
    /// chain's balance.
    fn line(&self) -> Line {
        Line::Final
    }
}

/// Finds blocks by time through header-only reads.
#[async_trait::async_trait]
impl Dated for Chain {
    async fn time(&self, position: u64) -> error::Result<Option<u64>> {
        Ok(Some(self.rpc.time(position).await?))
    }
}

/// Ether by `eth_getBalance`, a token by its `balanceOf`; both at the
/// confirmed block.
#[async_trait::async_trait]
impl Balances for Chain {
    /// `None` while the confirmed block is below `at`.
    async fn balance(
        &self,
        address: &base::Address,
        asset: &Asset,
        at: u64,
    ) -> error::Result<Option<Holding>> {
        let owner = Address::parse(&address.value, self.rpc.network())?;
        ensure!(
            owner.address() == address && asset.network == self.network,
            InvalidArgument,
            reason = "wrong_network",
            "not an address or asset of this Ethereum network"
        );
        let token = self.tokens.contract(asset)?;
        let finality = self.finality(self.rpc.tips().await?).await?;
        let position = finality.position();
        if position < at {
            return Ok(None);
        }
        let amount = self
            .rpc
            .balance_at(owner.as_native(), token.as_ref(), &finality)
            .await?;
        Ok(Some(Holding { position, amount }))
    }
}

/// Mined by its receipt, judged at the confirmed block; reverted by its
/// status.
#[async_trait::async_trait]
impl Confirmer for Chain {
    /// `None` while the confirmed block is below `at`; found only at or
    /// below it, confirmed.
    async fn confirm(&self, id: &TransactionId, at: u64) -> error::Result<Option<Confirmed>> {
        ensure!(
            id.network == self.network,
            InvalidArgument,
            reason = "wrong_network",
            "not a transaction of this Ethereum network"
        );
        let hash: B256 = id
            .id
            .parse()
            .wrap(Kind::InvalidArgument)
            .context("not an Ethereum transaction id")?;
        let finality = self.finality(self.rpc.tips().await?).await?;
        let position = finality.position();
        if position < at {
            return Ok(None);
        }
        let mined = self.rpc.mined_at(hash, finality.block()).await?;
        let mined = mined.filter(|(block, _)| *block <= position);
        Ok(Some(Confirmed {
            position,
            found: mined.map(|(block, _)| block),
            reverted: mined.is_some_and(|(_, reverted)| reverted),
        }))
    }
}
