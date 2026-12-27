//! Each organization's networks as they run here ([`Containers`]): one
//! `base::Container` an organization, over its own stored networks, nodes
//! and rows, built the first time a request or a job names it.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
};

use tasks::Worker as _;
use tokio::sync::OnceCell;

use super::{
    Chains, Transport,
    sdk::Stores,
    tasks::Queue,
    workers::index::{Index, Target},
};
use crate::{
    db::Db,
    models::{
        market_candle_1h::MarketCandles1hExchangeAssetMapCached, network, organization::OrgId,
    },
};

/// One organization's running networks: services and transports.
pub(crate) type Container = base::Container<Transport>;

/// Every organization's [`Container`].
pub(crate) struct Containers {
    /// Where the networks are stored, and their nodes turned off and counted.
    pub(super) db: Db,
    /// Where a network's index job is queued.
    pub(super) queue: Queue,
    /// Every chain the server runs: a network is registered by its chain.
    pub(super) chains: Chains,
    /// What the kept legs are valued by.
    candles: MarketCandles1hExchangeAssetMapCached,
    built: Mutex<BTreeMap<OrgId, Arc<OnceCell<Arc<Container>>>>>,
}

impl Containers {
    /// None built yet.
    pub(crate) fn new(
        db: Db,
        queue: Queue,
        chains: Chains,
        candles: MarketCandles1hExchangeAssetMapCached,
    ) -> Self {
        Self {
            db,
            queue,
            chains,
            candles,
            built: Mutex::default(),
        }
    }

    /// `container` as `org`'s, ready.
    #[cfg(test)]
    pub(crate) fn with(self, org: OrgId, container: Arc<Container>) -> Self {
        self.cell(&org).set(container).ok().expect("not built yet");
        self
    }

    /// The names of the chains the server runs.
    pub(crate) fn chains(&self) -> Vec<String> {
        self.chains.names()
    }

    /// The container of `org`, a kept organization; the first call builds
    /// it: every `enabled` network of a chain run here registered over its
    /// stored nodes, and its index job queued (one running stays). Takes a
    /// connection then: call it holding none.
    ///
    /// # Errors
    ///
    /// The read or the queue's write; the next call tries again.
    pub(crate) async fn get(&self, org: &OrgId) -> error::Result<Arc<Container>> {
        let cell = self.cell(org);
        let built = cell.get_or_try_init(|| async {
            let networks =
                dsql::with_conn(&self.db, async |c| network::db::find_all(c, org).await).await?;
            let storage = Stores::storage(self.db.clone(), org.clone(), self.candles.clone());
            let container = Container::new(storage);
            for network in networks.iter().filter(|network| network.enabled) {
                self.chains.register(&container, network, &self.db);
                let target = Target::new(org.clone(), &network.key());
                Index::enqueue(&self.queue, &target).await?;
            }
            Ok::<_, error::Error>(Arc::new(container))
        });
        built.await.cloned()
    }

    /// Where `org`'s container is, or is being built.
    fn cell(&self, org: &OrgId) -> Arc<OnceCell<Arc<Container>>> {
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        built.entry(org.clone()).or_default().clone()
    }
}
