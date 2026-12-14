//! [`Chain`]: Solana blocks as `base` blocks, finalized by the node when
//! available, with confirmations as fallback.

use base::{
    Addressed as _, Asset, Balances, Block, Blocks, Chained, Confirmed, Confirmer, Dated, Holding,
    Line, Network, Networked, Tips, TransactionId,
};
use error::ensure;

use crate::{Address, Client, Tokens};

/// Slots below the tip read by default ([`Chain::with_read_depth`]): about
/// 7 minutes.
pub const READ_DEPTH: u64 = 1_000;

/// One Solana cluster read from its node at confirmed commitment. Position
/// is the slot (skipped slots hold no block), height the block height. Legs are of SOL and of the
/// allowlisted tokens only.
pub struct Chain {
    rpc: Client,
    network: Network,
    tokens: Tokens,
    read_depth: u64,
    confirmations: u64,
}

impl Chain {
    /// Reads over `rpc`, indexing `tokens`, [`READ_DEPTH`] slots deep, with
    /// `confirmations` as the fallback finality depth.
    #[must_use]
    pub fn new(rpc: Client, tokens: Tokens, confirmations: u64) -> Self {
        let network = rpc.network().into();
        Self {
            rpc,
            network,
            tokens,
            read_depth: READ_DEPTH,
            confirmations,
        }
    }

    /// Reads nothing more than `read_depth` slots below the tip: an index
    /// further behind settles.
    #[must_use]
    pub const fn with_read_depth(mut self, read_depth: u64) -> Self {
        self.read_depth = read_depth;
        self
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

    async fn finality(&self, tips: Tips) -> error::Result<u64> {
        let fallback = tips.confirmed(self.confirmations);
        Ok(self
            .rpc
            .finalized()
            .await
            .map_or(fallback, |finalized| finalized.position.min(tips.position)))
    }

    /// `None` for a skipped slot.
    async fn block(&self, position: u64) -> error::Result<Option<Block>> {
        Ok(self.blocks(position, position).await?.first().cloned())
    }

    async fn blocks(&self, start: u64, end: u64) -> error::Result<Blocks> {
        self.rpc.blocks(start, end, &self.tokens).await
    }

    /// The tip less `read_depth`, not the block after the confirmed one
    /// (`read_depth` is at least `confirmations`), so confirmed blocks are
    /// read too. An index behind it settles at the chain's balance.
    fn line(&self) -> Line {
        Line::Depth(self.read_depth)
    }
}

/// Finds blocks by time through header-only reads.
#[async_trait::async_trait]
impl Dated for Chain {
    async fn time(&self, position: u64) -> error::Result<Option<u64>> {
        self.rpc.time(position).await
    }
}

/// SOL by `getBalance`, a token by the sum of the owner's accounts of its
/// mint; both finalized, at the slot the node answers at.
#[async_trait::async_trait]
impl Balances for Chain {
    /// `None` while the node's finalized slot is below `at`.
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
            "not an address or asset of this Solana network"
        );
        let mint = self.tokens.contract(asset)?;
        self.rpc.balance(owner.as_native(), mint.as_ref(), at).await
    }
}

/// Mined by its signature's status (history searched), judged at the
/// confirmed slot; reverted by its `err`.
#[async_trait::async_trait]
impl Confirmer for Chain {
    /// `None` while the confirmed slot is below `at`; found only once
    /// finalized, at or below it.
    async fn confirm(&self, id: &TransactionId, at: u64) -> error::Result<Option<Confirmed>> {
        ensure!(
            id.network == self.network,
            InvalidArgument,
            reason = "wrong_network",
            "not a transaction of this Solana network"
        );
        let position = self.finality(self.rpc.tips().await?).await?;
        if position < at {
            return Ok(None);
        }
        let mined = self.rpc.finalized_in(&id.id).await?;
        let mined = mined.filter(|(slot, _)| *slot <= position);
        Ok(Some(Confirmed {
            position,
            found: mined.map(|(slot, _)| slot),
            reverted: mined.is_some_and(|(_, failed)| failed),
        }))
    }
}
