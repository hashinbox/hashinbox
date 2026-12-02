//! A wallet's index: one asset of one address ([`WalletIndex`]), what a
//! caller asks to watch ([`WalletIndexTarget`]), where indexes are kept
//! ([`WalletIndexStore`]), and the part of the indexer that closes their
//! gaps ([`WalletIndexer`]).

use std::sync::Arc;

use error::{Context as _, Result, ensure};

use super::{GapCloser, IndexPart, IndexStore, Indexed, IntoIndex, Progress};
use crate::{Address, Addressed, Asset, Balances, Chained, Holding, Line, Network, Networked};

/// Where a new watch starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Birthday {
    /// At the chain's produced tip: no history.
    Fresh,
    /// At this position: history from there on.
    At(u64),
}

/// How far one asset of one address has been indexed. Progress is per
/// asset, so an asset added later backfills from its own birthday without
/// disturbing the address's other assets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalletIndex {
    /// The indexed address; keyed or watch-only.
    pub address: Address,
    /// The indexed asset, of the address's network.
    pub asset: Asset,
    /// The start asked for.
    pub requested_from: u64,
    /// The first block it reads: `requested_from`, the first block the node
    /// served when it no longer served that one, or where a jump or a
    /// settle moved it (on a chain that reads balances, a watch starts just
    /// below the line, so the next step settles it).
    pub birthday: u64,
    /// How far it has read.
    pub progress: Progress,
}

impl Indexed for WalletIndex {
    fn start(&self) -> u64 {
        self.birthday
    }

    fn progress(&self) -> &Progress {
        &self.progress
    }
}

/// A finished index is its own target.
#[async_trait::async_trait]
impl IntoIndex<Self> for WalletIndex {
    async fn index(&self) -> Result<Self> {
        let index = self.clone();
        Ok(index)
    }
}

impl Addressed for WalletIndex {
    fn address(&self) -> &Address {
        &self.address
    }
}

impl Networked for WalletIndex {
    fn network(&self) -> &Network {
        &self.address.network
    }
}

/// An asset of an address a caller wants indexed, from a start; the chain
/// fills in the rest ([`IntoIndex`]).
pub struct WalletIndexTarget {
    chain: Arc<dyn Chained>,
    address: Address,
    asset: Asset,
    start: Birthday,
    settles: bool,
}

impl WalletIndexTarget {
    /// `asset` of `address`, on `chain`, from its tip ([`Birthday::Fresh`]).
    #[must_use]
    pub fn new(chain: Arc<dyn Chained>, address: Address, asset: Asset) -> Self {
        Self {
            chain,
            address,
            asset,
            start: Birthday::Fresh,
            settles: false,
        }
    }

    /// Whether the chain reads balances ([`Balances`]): its index is opened
    /// by a settle, not read from its start.
    #[must_use]
    pub const fn with_settle(mut self, settles: bool) -> Self {
        self.settles = settles;
        self
    }

    /// From `start` instead.
    #[must_use]
    pub const fn with_birthday(mut self, start: Birthday) -> Self {
        self.start = start;
        self
    }
}

/// The tips; `requested_from` the start (the produced tip when fresh),
/// refused above the produced tip; the birthday: on a chain that settles or whose line is [`Line::Final`], the
/// block below the line, whatever the start (the next step settles it; the
/// confirmed block on [`Line::Final`]); else ([`Line::Depth`]) the start,
/// refused when older than the tip less the depth.
#[async_trait::async_trait]
impl IntoIndex<WalletIndex> for WalletIndexTarget {
    async fn index(&self) -> Result<WalletIndex> {
        let network = self.chain.network();
        ensure!(
            self.address.network == *network && self.asset.network() == network,
            InvalidArgument,
            reason = "wrong_network",
            "{:?} or {:?} is not of {network:?}",
            self.address.network,
            self.asset
        );
        let tips = self.chain.tips().await?;
        let requested_from = match self.start {
            Birthday::Fresh => tips.position,
            Birthday::At(position) => position,
        };
        ensure!(
            requested_from <= tips.position,
            InvalidArgument,
            reason = "invalid_start",
            "start {requested_from} is above the tip {}: start at it or below",
            tips.position
        );
        let confirmations = self.chain.confirmations();
        let birthday = match self.chain.line() {
            line @ Line::Depth(depth) if !self.settles => {
                let earliest = line.at(tips, confirmations);
                ensure!(
                    requested_from >= earliest,
                    InvalidArgument,
                    reason = "invalid_start",
                    "start {requested_from} is more than this network's max_depth \
                         of {depth} positions below the tip: start at {earliest} or later"
                );
                requested_from
            }
            line => line.at(tips, confirmations).saturating_sub(1),
        };
        Ok(WalletIndex {
            address: self.address.clone(),
            asset: self.asset.clone(),
            requested_from,
            birthday,
            progress: Progress::default(),
        })
    }
}

/// Where wallet indexes are kept: the shared [`IndexStore`] lifecycle plus
/// wallet-specific gap closure (`settle`, `restart`).
#[async_trait::async_trait]
pub trait WalletIndexStore: IndexStore<WalletIndex> {
    /// Settles `index` at `holding`, what the chain says it holds at a
    /// final position `S` (`holding.position`), in one write, no block
    /// kept: at `S`, an `adjustment` of `holding.amount` less the index's
    /// total (its live legs, none above `S`), none when that is zero; the
    /// index continuing from `S + 1`. Its pending sends stay:
    /// each one's transaction index settles itself. `false`: `S` already
    /// holds its adjustment; nothing written; try again later.
    ///
    /// # Errors
    ///
    /// When the store cannot read or write.
    async fn settle(&self, index: &WalletIndex, holding: &Holding) -> Result<bool>;

    /// Restarts `index` at `birthday`, the jump line it fell below, in one
    /// write: its birthday there, `indexed_at` unset, indexing; its
    /// `requested_from` and legs stay. Its pending sends are forgotten: one
    /// mined below `birthday` is never read. A store keeping coins archives
    /// those `index` still shows unspent and writes them off on its
    /// `indexed_at`.
    ///
    /// # Errors
    ///
    /// When the store cannot write.
    async fn restart(&self, index: &WalletIndex, birthday: u64) -> Result<()>;
}

/// Gap-closing policy for [`WalletIndexer`]: closes gaps below the line by
/// reading the chain's balance ([`Balances`]: a settle) or, without one, by
/// a jump ([`WalletIndexStore::restart`]).
pub struct WalletCloser {
    store: Arc<dyn WalletIndexStore>,
    chain: Arc<dyn Chained>,
    balances: Option<Arc<dyn Balances>>,
}

impl WalletCloser {
    async fn close_index(&self, index: &WalletIndex, line: u64, at: u64) -> Result<()> {
        let Some(balances) = &self.balances else {
            return self.store.restart(index, line).await;
        };
        let read = balances.balance(&index.address, &index.asset, at);
        let Some(holding) = read.await? else {
            return Ok(());
        };
        self.store.settle(index, &holding).await?;
        Ok(())
    }
}

impl Networked for WalletCloser {
    fn network(&self) -> &Network {
        self.chain.network()
    }
}

#[async_trait::async_trait]
impl GapCloser for WalletCloser {
    type Item = WalletIndex;
    type Store = dyn WalletIndexStore;

    fn store(&self) -> &Self::Store {
        self.store.as_ref()
    }

    fn span(&self, index: &Self::Item) -> tracing::Span {
        tracing::info_span!(
            "index.close",
            wallet = %index.address.value,
            asset = %index.asset.id
        )
    }

    async fn close_one(&self, index: &Self::Item, line: u64, confirmed: u64) -> Result<()> {
        self.close_index(index, line, confirmed)
            .await
            .with_context(|| format!("wallet index {} {}", index.address.value, index.asset.id))
    }
}

/// The wallet indexes of one network, as one part of its
/// [`Indexer`](crate::Indexer): their gaps below the line closed by the
/// chain's balance ([`Balances`]: a settle) or, without one, by a jump.
pub type WalletIndexer = IndexPart<WalletCloser>;

impl WalletIndexer {
    /// The indexes of `store` on `chain`, settled through `balances` when
    /// the chain reads them.
    #[must_use]
    pub fn new(
        store: Arc<dyn WalletIndexStore>,
        chain: Arc<dyn Chained>,
        balances: Option<Arc<dyn Balances>>,
    ) -> Self {
        Self::from(WalletCloser {
            store,
            chain,
            balances,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Chain,
        testing::{Served, fixtures},
    };

    /// What alice's native index from `start` becomes on a chain with
    /// `line`, settling or not.
    async fn index(line: Line, settles: bool, start: Birthday) -> Result<WalletIndex> {
        let network = Network::new(Chain::from_static("test"), "lined");
        let (address, asset) = (
            Address::new(network.clone(), "alice"),
            Asset::native(network.clone()),
        );
        // At tip 100, confirmed through 90.
        let chain =
            Served::new(vec![fixtures::block(&network, 100, 0, vec![])], 10).with_line(line);
        let target = WalletIndexTarget::new(Arc::new(chain), address, asset);
        target
            .with_birthday(start)
            .with_settle(settles)
            .index()
            .await
    }

    #[tokio::test]
    async fn a_start_older_than_the_depth_line_is_refused() {
        let error = index(Line::Depth(30), false, Birthday::At(69))
            .await
            .unwrap_err();
        assert_eq!(error.reason.as_deref(), Some("invalid_start"));
        assert!(error.message.contains("start at 70"), "{error}");
        for (start, from) in [(Birthday::At(70), 70), (Birthday::Fresh, 100)] {
            let index = index(Line::Depth(30), false, start).await.unwrap();
            assert_eq!((index.requested_from, index.birthday), (from, from));
            assert_eq!(index.progress, Progress::default());
        }
    }

    #[tokio::test]
    async fn a_start_above_the_tip_is_refused() {
        for (line, settles) in [
            (Line::Depth(30), false),
            (Line::Final, false),
            (Line::Depth(30), true),
        ] {
            for start in [101, u64::MAX] {
                let error = index(line, settles, Birthday::At(start)).await.unwrap_err();
                assert_eq!(error.reason.as_deref(), Some("invalid_start"), "{error}");
            }
            assert!(index(line, settles, Birthday::At(100)).await.is_ok());
        }
    }

    #[tokio::test]
    async fn a_final_line_starts_at_the_final_block_whatever_the_start() {
        for (start, from) in [(Birthday::At(2), 2), (Birthday::Fresh, 100)] {
            let index = index(Line::Final, false, start).await.unwrap();
            assert_eq!((index.requested_from, index.birthday), (from, 90));
        }
    }

    #[tokio::test]
    async fn a_settling_depth_line_starts_below_the_line_whatever_the_start() {
        for (start, from) in [(Birthday::At(2), 2), (Birthday::Fresh, 100)] {
            let index = index(Line::Depth(30), true, start).await.unwrap();
            assert_eq!((index.requested_from, index.birthday), (from, 69));
        }
    }
}
