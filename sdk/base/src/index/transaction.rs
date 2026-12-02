//! A sent transaction's index ([`TransactionIndex`]): it starts at the tip
//! it was broadcast at, moves forward with every block kept, and notes the
//! block the transaction is found in. What a sender asks to watch
//! ([`TransactionIndexTarget`]), where indexes are kept
//! ([`TransactionIndexStore`]), and the part of the indexer that closes
//! their gaps ([`TransactionIndexer`]), with the chain's [`Confirmer`].

use std::sync::Arc;

use error::{Result, ensure};

use super::{GapCloser, IndexPart, IndexState, IndexStore, Indexed, IntoIndex, Progress};
use crate::{Address, Chained, Network, Networked, Transaction, TransactionId};

/// How far the blocks after a transaction's broadcast have been read for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransactionIndex {
    /// The transaction looked for.
    pub transaction: TransactionId,
    /// The tip when it was broadcast: the first block it reads.
    pub broadcasted_at: u64,
    /// Solana's last valid block height; `None`: it never expires.
    pub expires_height: Option<u64>,
    /// The position it is mined in; `None` until found. A found index is
    /// no longer read.
    pub found: Option<u64>,
    /// Whether its transaction, found, reverted (only its fee paid): its
    /// transaction's own outcome, filled in by a store when it reads the
    /// index.
    pub reverted: bool,
    /// How far it has read.
    pub progress: Progress,
    /// Its network's confirmed position, as the indexer last read the tip
    /// ([`crate::Tips::confirmed`]): filled in by a store when it reads the index;
    /// `None` while unknown.
    pub confirmed: Option<u64>,
}

/// Where a watched transaction stands ([`TransactionIndex::status`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionStatus {
    /// In a final block: paid.
    Final,
    /// In a final block, reverted: only its fee paid.
    Reverted,
    /// Given up: its gap could not be closed (a Bitcoin jump).
    GivenUp,
    /// In none of the blocks read since it was broadcast, through the final
    /// one.
    Missing,
    /// Not known yet: found above the final block, or not read that far.
    Unknown,
}

impl TransactionIndex {
    /// Where its transaction stands, by its state and its network's
    /// confirmed position. Expiry (Solana) is its sender's to judge, by the
    /// height of a block at or below it ([`Self::expired`]).
    #[must_use]
    pub fn status(&self) -> TransactionStatus {
        let confirmed = self.confirmed;
        let read = (self.progress.indexed_at.zip(confirmed)).is_some_and(|(at, end)| at >= end);
        if let Some(found) = self.found {
            return match confirmed {
                Some(end) if found <= end && self.reverted => TransactionStatus::Reverted,
                Some(end) if found <= end => TransactionStatus::Final,
                _ => TransactionStatus::Unknown,
            };
        }
        match self.progress.state {
            IndexState::NoData => TransactionStatus::GivenUp,
            IndexState::Indexing if read => TransactionStatus::Missing,
            IndexState::Indexing | IndexState::Paused => TransactionStatus::Unknown,
        }
    }

    /// Whether its transaction can never land (Solana): [`TransactionStatus::Missing`]
    /// (read through the confirmed position, not found) and `height`, of a
    /// block at or below that position, above its `expires_height`.
    #[must_use]
    pub fn expired(&self, height: u64) -> bool {
        self.status() == TransactionStatus::Missing
            && self.expires_height.is_some_and(|expires| expires < height)
    }

    /// Whether its transaction is stuck and worth a bump, judged by the
    /// blocks it read, so a lagging indexer never makes one due:
    ///
    /// - one that expires (Solana) cannot be replaced in flight: never due;
    ///   its sender drops it once [`Self::expired`] and signs
    ///   anew;
    /// - one that never expires is replaced in flight: due once it is in
    ///   none of the blocks read through the final one, and those reach
    ///   `bump_after` past its `broadcasted_at`.
    ///
    /// How many bumps a payment may have is its sender's to judge.
    #[must_use]
    pub fn bump_due(&self, bump_after: u64) -> bool {
        let Some(read) = self.progress.indexed_at else {
            return false;
        };
        self.status() == TransactionStatus::Missing
            && self.expires_height.is_none()
            && read.saturating_sub(self.broadcasted_at) >= bump_after
    }
}

impl Indexed for TransactionIndex {
    fn start(&self) -> u64 {
        self.broadcasted_at
    }

    fn progress(&self) -> &Progress {
        &self.progress
    }

    /// As for any index, but none once found: a transaction is mined once,
    /// so it stays on the block it was found in, and no block after is read
    /// for it. A reorg that takes that block back clears `found` and it
    /// reads on.
    fn next(&self) -> Option<u64> {
        if self.found.is_some() {
            return None;
        }
        self.progress
            .indexed_at
            .map_or(Some(self.broadcasted_at), |position| {
                position.checked_add(1)
            })
    }
}

/// A finished index is its own target.
#[async_trait::async_trait]
impl IntoIndex<Self> for TransactionIndex {
    async fn index(&self) -> Result<Self> {
        let index = self.clone();
        Ok(index)
    }
}

impl Networked for TransactionIndex {
    fn network(&self) -> &Network {
        &self.transaction.network
    }
}

/// A transaction about to be broadcast, to be looked for in the blocks
/// after; the chain fills in the rest ([`IntoIndex`]).
pub struct TransactionIndexTarget {
    chain: Arc<dyn Chained>,
    transaction: TransactionId,
    expires_height: Option<u64>,
}

impl TransactionIndexTarget {
    /// `transaction`, on `chain`; it never expires.
    #[must_use]
    pub fn new(chain: Arc<dyn Chained>, transaction: TransactionId) -> Self {
        Self {
            chain,
            transaction,
            expires_height: None,
        }
    }

    /// Solana: its blockhash's last valid block height.
    #[must_use]
    pub const fn with_expires_height(mut self, height: u64) -> Self {
        self.expires_height = Some(height);
        self
    }
}

/// `broadcasted_at` is the produced tip now: it is made just before the
/// broadcast.
#[async_trait::async_trait]
impl IntoIndex<TransactionIndex> for TransactionIndexTarget {
    async fn index(&self) -> Result<TransactionIndex> {
        let network = self.chain.network();
        ensure!(
            self.transaction.network == *network,
            InvalidArgument,
            reason = "wrong_network",
            "{:?} is not of {network:?}",
            self.transaction
        );
        Ok(TransactionIndex {
            transaction: self.transaction.clone(),
            broadcasted_at: self.chain.tips().await?.position,
            expires_height: self.expires_height,
            found: None,
            reverted: false,
            progress: Progress::default(),
            confirmed: None,
        })
    }
}

/// What a [`Confirmer`] judged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Confirmed {
    /// The final block it was judged at.
    pub position: u64,
    /// The block it is mined in, at or below `position`; `None`: not mined
    /// through it.
    pub found: Option<u64>,
    /// Whether it reverted in `found` (only its fee paid); `false` when not
    /// found.
    pub reverted: bool,
}

/// A chain that can tell whether a transaction was mined, by its id:
/// optional, a [`Service`](crate::Service) may lack it.
#[async_trait::async_trait]
pub trait Confirmer: Networked + Send + Sync {
    /// Whether transaction `id` was mined, judged at a final block at or
    /// after `at`. `None`: the chain has not finalized `at` yet.
    ///
    /// # Errors
    ///
    /// When the node cannot answer.
    async fn confirm(&self, id: &TransactionId, at: u64) -> Result<Option<Confirmed>>;
}

/// Where transaction indexes are kept: the shared [`IndexStore`] lifecycle
/// plus transaction-specific settlement, deletion, and in-flight reads.
#[async_trait::async_trait]
pub trait TransactionIndexStore: IndexStore<TransactionIndex> {
    /// Settles `index` as the chain's [`Confirmer`] judged it (`confirmed`),
    /// in one write, no block kept: read through `confirmed.position`, the
    /// index continuing from the position after; when mined, found at
    /// `confirmed.found`, its transaction's outcome `confirmed.reverted`.
    ///
    /// # Errors
    ///
    /// When the store cannot write.
    async fn settle(&self, index: &TransactionIndex, confirmed: &Confirmed) -> Result<()>;

    /// Gives `index` up, in one write: [`IndexState::NoData`], and its
    /// transaction forgotten while pending (`jump`), as a wallet's jump
    /// forgets it: one mined inside the gap is never read.
    ///
    /// # Errors
    ///
    /// When the store cannot write.
    async fn give_up(&self, index: &TransactionIndex) -> Result<()>;

    /// Forgets `index`: its sender is done with it.
    ///
    /// # Errors
    ///
    /// When the store cannot write.
    async fn delete(&self, index: &TransactionIndex) -> Result<()>;

    /// The transactions in flight that `sender` pays (a spent, burned or
    /// fee leg), as signed: an Ethereum sender's next nonce follows them,
    /// whatever a node's mempool shows.
    ///
    /// # Errors
    ///
    /// When the store cannot read.
    async fn find_sent(&self, sender: &Address) -> Result<Vec<Transaction>>;
}

/// A [`TransactionIndexStore`] that keeps nothing: nothing watched, nothing
/// in flight. For a caller that tracks no sends (tests, examples).
#[derive(Clone, Copy, Debug, Default)]
pub struct NoTransactionIndexes;

#[async_trait::async_trait]
impl IndexStore<TransactionIndex> for NoTransactionIndexes {
    async fn insert(&self, _: &dyn IntoIndex<TransactionIndex>) -> Result<()> {
        Ok(())
    }

    async fn find_all(&self, _: &Network) -> Result<Vec<TransactionIndex>> {
        Ok(Vec::new())
    }

    async fn move_start(&self, _: &TransactionIndex, _: u64) -> Result<()> {
        Ok(())
    }

    async fn set_state(&self, _: &TransactionIndex, _: IndexState, _: Option<&str>) -> Result<()> {
        Ok(())
    }
}

#[async_trait::async_trait]
impl TransactionIndexStore for NoTransactionIndexes {
    async fn settle(&self, _: &TransactionIndex, _: &Confirmed) -> Result<()> {
        Ok(())
    }

    async fn give_up(&self, _: &TransactionIndex) -> Result<()> {
        Ok(())
    }

    async fn delete(&self, _: &TransactionIndex) -> Result<()> {
        Ok(())
    }

    async fn find_sent(&self, _: &Address) -> Result<Vec<Transaction>> {
        Ok(Vec::new())
    }
}

/// Gap-closing policy for [`TransactionIndexer`]: closes gaps below the line
/// through the chain's [`Confirmer`] (a settle) or, without one, gives them
/// up ([`TransactionIndexStore::give_up`]).
pub struct TransactionCloser {
    store: Arc<dyn TransactionIndexStore>,
    chain: Arc<dyn Chained>,
    confirmer: Option<Arc<dyn Confirmer>>,
}

impl Networked for TransactionCloser {
    fn network(&self) -> &Network {
        self.chain.network()
    }
}

#[async_trait::async_trait]
impl GapCloser for TransactionCloser {
    type Item = TransactionIndex;
    type Store = dyn TransactionIndexStore;

    fn store(&self) -> &Self::Store {
        self.store.as_ref()
    }

    fn span(&self, index: &Self::Item) -> tracing::Span {
        tracing::info_span!("index.close", txid = %index.transaction.id)
    }

    async fn close_one(&self, index: &Self::Item, _line: u64, confirmed: u64) -> Result<()> {
        let Some(confirmer) = &self.confirmer else {
            return self.store.give_up(index).await;
        };
        let Some(confirmed) = confirmer.confirm(&index.transaction, confirmed).await? else {
            return Ok(());
        };
        self.store.settle(index, &confirmed).await
    }
}

/// The transaction indexes of one network, as one part of its
/// [`Indexer`](crate::Indexer): their gaps below the line closed by the
/// chain ([`Confirmer`]: a settle) or, without one, given up.
pub type TransactionIndexer = IndexPart<TransactionCloser>;

impl TransactionIndexer {
    /// The indexes of `store` on `chain`, settled through `confirmer` when
    /// the chain has one.
    #[must_use]
    pub fn new(
        store: Arc<dyn TransactionIndexStore>,
        chain: Arc<dyn Chained>,
        confirmer: Option<Arc<dyn Confirmer>>,
    ) -> Self {
        Self::from(TransactionCloser {
            store,
            chain,
            confirmer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{IndexState, Progress, TransactionIndex, TransactionStatus};
    use crate::{Chain, Network, TransactionId};

    /// Broadcast at 10, confirmed position 20.
    fn index(found: Option<u64>, through: Option<u64>, state: IndexState) -> TransactionIndex {
        TransactionIndex {
            transaction: TransactionId::new(Network::new(Chain::new("c"), "n"), "t"),
            broadcasted_at: 10,
            expires_height: None,
            found,
            reverted: false,
            progress: Progress {
                indexed_at: through,
                state,
                reason: None,
            },
            confirmed: Some(20),
        }
    }

    #[test]
    fn its_status_follows_its_state() {
        use IndexState::{Indexing, NoData, Paused};
        use TransactionStatus as Status;
        let reverted = |found| TransactionIndex {
            reverted: true,
            ..index(Some(found), Some(25), Indexing)
        };
        let cases = [
            (index(Some(20), Some(25), Indexing), Status::Final),
            (index(Some(21), Some(25), Indexing), Status::Unknown),
            (reverted(20), Status::Reverted),
            (reverted(21), Status::Unknown),
            (index(None, Some(25), NoData), Status::GivenUp),
            (index(None, None, Indexing), Status::Unknown),
            (index(None, Some(19), Indexing), Status::Unknown),
            (index(None, Some(20), Indexing), Status::Missing),
            (index(None, Some(25), Paused), Status::Unknown),
        ];
        for (index, status) in cases {
            assert_eq!(index.status(), status, "{index:?}");
        }
        let found = TransactionIndex {
            expires_height: Some(19),
            ..index(Some(20), Some(20), Indexing)
        };
        assert_eq!(found.status(), Status::Final);
        let unknown_final = TransactionIndex {
            confirmed: None,
            ..index(Some(20), Some(25), Indexing)
        };
        assert_eq!(unknown_final.status(), Status::Unknown);
    }

    #[test]
    fn solana_expiry_is_by_the_height_of_a_block_at_or_below_the_confirmed_position() {
        // Read through the confirmed position 20, not found; a kept block at
        // or below it has `height`.
        let expiring = |expires, through| TransactionIndex {
            expires_height: Some(expires),
            ..index(None, Some(through), IndexState::Indexing)
        };
        assert!(expiring(14, 20).expired(15));
        assert!(!expiring(15, 20).expired(15), "not past yet");
        assert!(!expiring(14, 19).expired(15), "not read through");
        assert!(
            !index(None, Some(20), IndexState::Indexing).expired(15),
            "never expires"
        );
        let found = TransactionIndex {
            expires_height: Some(14),
            ..index(Some(20), Some(20), IndexState::Indexing)
        };
        assert!(!found.expired(15), "found");
        assert_eq!(expiring(14, 20).status(), TransactionStatus::Missing);
    }
}
