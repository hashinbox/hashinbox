//! What the [`Indexer`](crate::Indexer) moves over a network's blocks: one
//! kind of index each, a wallet's ([`WalletIndex`]) and a sent
//! transaction's ([`TransactionIndex`]), with what both share:
//! [`Progress`], [`Indexed`], [`IntoIndex`], [`IndexStore`], [`GapCloser`],
//! and [`IndexPart`].

mod transaction;
mod wallet;

pub use transaction::{
    Confirmed, Confirmer, NoTransactionIndexes, TransactionCloser, TransactionIndex,
    TransactionIndexStore, TransactionIndexTarget, TransactionIndexer, TransactionStatus,
};
pub use wallet::{
    Birthday, WalletCloser, WalletIndex, WalletIndexStore, WalletIndexTarget, WalletIndexer,
};

use error::Result;
use tracing::Instrument as _;

use crate::{BlockHeader, Indexes, Network, Networked, NotServed};

/// Items a kind settles per step at most ([`crate::Indexes::close`]); a
/// jump or a give-up takes them all.
const CLOSES: usize = 8;

/// Whether an index is scanned; set only on events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndexState {
    /// Scanned: the state it is made in, and resumed to.
    #[default]
    Indexing,
    /// Skipped until resumed; resumed, it backfills what it missed.
    Paused,
    /// Skipped: the node no longer serves a block it needs, or it was given
    /// up.
    NoData,
}

/// How far an index has read, and in what state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    /// Scanned through this position; `None` before the first.
    pub indexed_at: Option<u64>,
    /// Whether it is scanned.
    pub state: IndexState,
    /// Why it is [`IndexState::NoData`]; `None` otherwise.
    pub reason: Option<String>,
}

/// What the indexer needs of either kind.
pub trait Indexed {
    /// The first block it reads: a wallet's `birthday`, a transaction's
    /// `broadcasted_at`.
    fn start(&self) -> u64;

    /// How far it has read.
    fn progress(&self) -> &Progress;

    /// The next block to read: after `indexed_at`, or [`Self::start`] while
    /// it has not started; `None` past the last representable one.
    fn next(&self) -> Option<u64> {
        self.progress()
            .indexed_at
            .map_or(Some(self.start()), |position| position.checked_add(1))
    }

    /// Whether it is scanned through `last`, the network's last kept block.
    fn caught_up(&self, last: Option<&BlockHeader>) -> bool {
        match (self.next(), last) {
            (None, _) | (Some(_), None) => true,
            (Some(next), Some(last)) => next > last.position,
        }
    }
}

/// Something that becomes an index of kind `I`: a target, which the chain
/// fills in, or a finished index, its own target.
#[async_trait::async_trait]
pub trait IntoIndex<I>: Send + Sync {
    /// The index.
    ///
    /// # Errors
    ///
    /// When the chain cannot answer, or refuses the target.
    async fn index(&self) -> Result<I>;
}

/// Where indexes of kind `I` are kept: the lifecycle operations every index
/// kind shares regardless of how it settles gaps.
#[async_trait::async_trait]
pub trait IndexStore<I: Indexed>: Send + Sync {
    /// Keeps the index `index` becomes; one already kept stays as it is.
    ///
    /// # Errors
    ///
    /// When the chain cannot answer or refuses the target, or the store
    /// cannot write.
    async fn insert(&self, index: &dyn IntoIndex<I>) -> Result<()>;

    /// Every index of `network`, whatever its state.
    ///
    /// # Errors
    ///
    /// When the store cannot read.
    async fn find_all(&self, network: &Network) -> Result<Vec<I>>;

    /// The lowest [`Indexed::next`] of `network`'s [`IndexState::Indexing`]
    /// indexes at or above `from` and at or below `through`; with `None`,
    /// at or above `from`. `None` when no index qualifies. By default
    /// from [`Self::find_all`].
    ///
    /// # Errors
    ///
    /// When the store cannot read.
    async fn find_next(
        &self,
        network: &Network,
        from: u64,
        through: Option<u64>,
    ) -> Result<Option<u64>> {
        Ok(lowest_next(&self.find_all(network).await?, from, through))
    }

    /// `network`'s [`IndexState::Indexing`] indexes whose [`Indexed::next`]
    /// is below `below`, furthest behind first, at most `limit`. By default
    /// from [`Self::find_all`].
    ///
    /// # Errors
    ///
    /// When the store cannot read.
    async fn find_behind(&self, network: &Network, below: u64, limit: usize) -> Result<Vec<I>> {
        Ok(behind(self.find_all(network).await?, below, limit))
    }

    /// Moves the start of `index` to `start`, only while it has not started
    /// (`indexed_at` unset).
    ///
    /// # Errors
    ///
    /// When the store cannot write.
    async fn move_start(&self, index: &I, start: u64) -> Result<()>;

    /// Sets the state of `index`, and its reason (`None` clears it).
    ///
    /// # Errors
    ///
    /// When the store cannot write.
    async fn set_state(&self, index: &I, state: IndexState, reason: Option<&str>) -> Result<()>;
}

/// How one kind of index closes gaps below the chain's line: the only policy
/// that differs between index kinds. Wrap in [`IndexPart`] to supply
/// [`Indexes`] (`next`, `close`, `skip`) to an [`Indexer`](crate::Indexer).
#[async_trait::async_trait]
pub trait GapCloser: Networked + Send + Sync {
    /// The index type this closes.
    type Item: Indexed + Send + Sync;
    /// Where items of this kind are kept.
    type Store: IndexStore<Self::Item> + ?Sized;

    /// The store holding items of this kind.
    fn store(&self) -> &Self::Store;

    /// The `index.close` span identifying `item` while its gap is closed.
    fn span(&self, item: &Self::Item) -> tracing::Span;

    /// Closes `item`'s gap below `line`, at `confirmed`, the chain's
    /// confirmed position.
    ///
    /// # Errors
    ///
    /// When the chain or store fails.
    async fn close_one(&self, item: &Self::Item, line: u64, confirmed: u64) -> Result<()>;
}

/// One kind of index over a network's blocks: implements [`Indexes`]
/// (`next`, `close`, `skip`) once for any [`GapCloser`].
pub struct IndexPart<C>(C);

impl<C> From<C> for IndexPart<C> {
    fn from(closer: C) -> Self {
        Self(closer)
    }
}

impl<C: Networked> Networked for IndexPart<C> {
    fn network(&self) -> &Network {
        self.0.network()
    }
}

#[async_trait::async_trait]
impl<C: GapCloser> Indexes for IndexPart<C> {
    async fn next(&self, from: u64, through: Option<u64>) -> Result<Option<u64>> {
        self.0
            .store()
            .find_next(self.network(), from, through)
            .await
    }

    /// Closes the gaps of at most [`CLOSES`] indexes whose next block is
    /// below `line`, at `confirmed`; one failing does not stop the others,
    /// and the first failure is the answer.
    async fn close(&self, line: u64, confirmed: u64) -> Result<()> {
        let behind = self.0.store().find_behind(self.network(), line, CLOSES);
        let mut failed = None;
        for item in &behind.await? {
            let span = self.0.span(item);
            let closed = self.0.close_one(item, line, confirmed).instrument(span);
            if let Err(error) = closed.await {
                failed.get_or_insert(error);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    async fn skip(&self, below: u64, start: u64) -> Result<Skipped> {
        let mut skipped = Skipped::default();
        let behind = self
            .0
            .store()
            .find_behind(self.network(), below, usize::MAX);
        for item in &behind.await? {
            let Some(position) = item.next() else {
                continue;
            };
            if item.progress().indexed_at.is_none() {
                self.0.store().move_start(item, start).await?;
                skipped.moved = true;
            } else {
                let reason = NotServed { position }.to_string();
                let state = IndexState::NoData;
                self.0.store().set_state(item, state, Some(&reason)).await?;
                skipped.stopped = true;
            }
        }
        Ok(skipped)
    }
}

/// What one kind's `skip` did ([`crate::Indexes::skip`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Skipped {
    /// An unstarted item now starts at the first block served.
    pub moved: bool,
    /// A started item is [`IndexState::NoData`].
    pub stopped: bool,
}

impl Skipped {
    /// What `self` and `other` did together.
    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        Self {
            moved: self.moved || other.moved,
            stopped: self.stopped || other.stopped,
        }
    }
}

/// The lowest [`Indexed::next`] of the indexing `items` at or above `from`
/// and at or below `through` (`None`: no bound): a store's default
/// `find_next`.
fn lowest_next<I: Indexed>(items: &[I], from: u64, through: Option<u64>) -> Option<u64> {
    items
        .iter()
        .filter(|item| item.progress().state == IndexState::Indexing)
        .filter_map(Indexed::next)
        .filter(|next| *next >= from && through.is_none_or(|through| *next <= through))
        .min()
}

/// The indexing `items` whose [`Indexed::next`] is below `below`, furthest
/// behind first, at most `limit`: a store's default `find_behind`.
fn behind<I: Indexed>(items: Vec<I>, below: u64, limit: usize) -> Vec<I> {
    let mut behind: Vec<I> = items
        .into_iter()
        .filter(|item| item.progress().state == IndexState::Indexing)
        .filter(|item| item.next().is_some_and(|next| next < below))
        .collect();
    behind.sort_by_key(Indexed::next);
    behind.truncate(limit);
    behind
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use error::Error;

    use super::*;
    use crate::Chain;

    #[derive(Clone)]
    struct Item {
        id: usize,
        start: u64,
        progress: Progress,
    }

    impl Indexed for Item {
        fn start(&self) -> u64 {
            self.start
        }

        fn progress(&self) -> &Progress {
            &self.progress
        }
    }

    #[derive(Default)]
    struct FakeStore(Mutex<Vec<Item>>);

    #[async_trait::async_trait]
    impl IndexStore<Item> for FakeStore {
        async fn insert(&self, index: &dyn IntoIndex<Item>) -> Result<()> {
            let item = index.index().await?;
            self.0.lock().unwrap().push(item);
            Ok(())
        }

        async fn find_all(&self, _network: &Network) -> Result<Vec<Item>> {
            Ok(self.0.lock().unwrap().clone())
        }

        async fn move_start(&self, index: &Item, start: u64) -> Result<()> {
            if let Some(kept) = self.0.lock().unwrap().iter_mut().find(|i| i.id == index.id)
                && kept.progress.indexed_at.is_none()
            {
                kept.start = start;
            }
            Ok(())
        }

        async fn set_state(
            &self,
            index: &Item,
            state: IndexState,
            reason: Option<&str>,
        ) -> Result<()> {
            if let Some(kept) = self.0.lock().unwrap().iter_mut().find(|i| i.id == index.id) {
                kept.progress.state = state;
                kept.progress.reason = reason.map(str::to_owned);
            }
            Ok(())
        }
    }

    struct FakeCloser {
        network: Network,
        store: FakeStore,
        fail_ids: Vec<usize>,
        closed: Mutex<Vec<usize>>,
    }

    impl Networked for FakeCloser {
        fn network(&self) -> &Network {
            &self.network
        }
    }

    #[async_trait::async_trait]
    impl GapCloser for FakeCloser {
        type Item = Item;
        type Store = FakeStore;

        fn store(&self) -> &Self::Store {
            &self.store
        }

        fn span(&self, item: &Self::Item) -> tracing::Span {
            tracing::info_span!("index.close", id = item.id)
        }

        async fn close_one(&self, item: &Self::Item, _line: u64, _confirmed: u64) -> Result<()> {
            self.closed.lock().unwrap().push(item.id);
            if self.fail_ids.contains(&item.id) {
                return Err(Error::unavailable(format!("failed {}", item.id)));
            }
            Ok(())
        }
    }

    fn item(id: usize, start: u64, indexed_at: Option<u64>) -> Item {
        Item {
            id,
            start,
            progress: Progress {
                indexed_at,
                state: IndexState::Indexing,
                reason: None,
            },
        }
    }

    #[tokio::test]
    async fn close_caps_at_batch_continues_past_errors_and_returns_the_first() {
        let items: Vec<Item> = (0..10).map(|id| item(id, id as u64, None)).collect();
        let part = IndexPart::from(FakeCloser {
            network: Network::new(Chain::from_static("test"), "part"),
            store: FakeStore(Mutex::new(items)),
            fail_ids: vec![2, 5],
            closed: Mutex::new(Vec::new()),
        });
        assert_eq!(part.next(3, Some(7)).await.unwrap(), Some(3));
        let error = part.close(100, 90).await.unwrap_err();
        assert_eq!(error.message, "failed 2");
        assert_eq!(
            *part.0.closed.lock().unwrap(),
            (0..CLOSES).collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn skip_moves_unstarted_and_stops_started_items() {
        let items = vec![item(0, 5, None), item(1, 0, Some(9)), item(2, 50, None)];
        let part = IndexPart::from(FakeCloser {
            network: Network::new(Chain::from_static("test"), "part"),
            store: FakeStore(Mutex::new(items)),
            fail_ids: Vec::new(),
            closed: Mutex::new(Vec::new()),
        });
        let skipped = part.skip(20, 30).await.unwrap();
        assert_eq!(
            skipped,
            Skipped {
                moved: true,
                stopped: true,
            }
        );
        let stored = part.0.store.0.lock().unwrap().clone();
        assert_eq!(
            (stored[0].start, stored[0].progress.state),
            (30, IndexState::Indexing)
        );
        assert_eq!(stored[1].progress.state, IndexState::NoData);
        assert_eq!(
            stored[1].progress.reason.as_deref(),
            Some("node no longer serves block 10")
        );
        assert_eq!(
            (stored[2].start, stored[2].progress.state),
            (50, IndexState::Indexing)
        );
    }
}
