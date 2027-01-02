//! Shared server networks and per-organization containers ([`Containers`]):
//! one server `base::Container<Transport>` over configured networks and server
//! nodes (`org_id IS NULL`) driving the shared indexer and prune workers, plus
//! lazy per-organization `base::Container<OrgTransport>` instances over each
//! organization's rows and optional custom nodes (falling back to the live
//! server transport).

use std::{
    collections::BTreeMap,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::{Mutex as AsyncMutex, OnceCell, OwnedMutexGuard};

use super::{
    Chains, OrgTransport, Transport,
    sdk::{ServerStores, Stores},
    tasks::Queue,
};
use crate::{
    db::Db,
    models::{
        Endpoints, endpoint, endpoint_route,
        market_candle_1h::MarketCandles1hExchangeAssetMapCached, network, organization::OrgId,
    },
};

/// The server's shared networks: server nodes and multi-org indexer.
pub(crate) type Container = base::Container<Transport>;

/// One organization's running networks: org-scoped stores and optional custom
/// nodes falling back to the server's transport.
pub(crate) type OrgContainer = base::Container<OrgTransport>;

/// A built per-organization container and the network generation it last
/// synced with.
struct OrgEntry {
    container: Arc<OrgContainer>,
    generation: AtomicU64,
    sync: AsyncMutex<()>,
}

/// Per-(owner, network) serialization map for endpoint/route writes and live
/// reloads.
type EndpointLocks = RwLock<BTreeMap<(Option<OrgId>, base::Network), Arc<AsyncMutex<()>>>>;

/// The server [`Container`] and every organization's lazy [`OrgContainer`].
pub(crate) struct Containers {
    /// Where the networks are stored, and their nodes turned off and counted.
    pub(super) db: Db,
    /// Where a network's index job is queued.
    pub(super) queue: Queue,
    /// Every chain the server runs: a network is registered by its chain.
    pub(super) chains: Chains,
    /// What the kept legs are valued by.
    candles: MarketCandles1hExchangeAssetMapCached,
    /// The one server container (server RPC nodes, shared indexer).
    server: Arc<OnceCell<Arc<Container>>>,
    /// Incremented whenever a new network is added via `POST /api/networks`.
    generation: AtomicU64,
    /// Per-organization lazy containers (read-mostly: `RwLock` avoids writer
    /// contention and `OrgId` cloning on cache hits).
    built: RwLock<BTreeMap<OrgId, Arc<OnceCell<Arc<OrgEntry>>>>>,
    /// Per-(owner, network) serialization for endpoint/route writes and live
    /// transport reloads so concurrent edits cannot reload out of commit order.
    endpoint_locks: EndpointLocks,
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
            server: Arc::new(OnceCell::new()),
            generation: AtomicU64::new(0),
            built: RwLock::default(),
            endpoint_locks: RwLock::default(),
        }
    }

    /// Sets the server container directly (tests).
    #[cfg(test)]
    pub(crate) fn with_server(self, container: Arc<Container>) -> Self {
        self.server.set(container).ok().expect("server not built");
        self
    }

    /// Sets `org`'s container directly (tests).
    #[cfg(test)]
    pub(crate) fn with(self, org: OrgId, container: Arc<OrgContainer>) -> Self {
        let entry = Arc::new(OrgEntry {
            container,
            generation: AtomicU64::new(self.generation.load(Ordering::Acquire)),
            sync: AsyncMutex::new(()),
        });
        self.cell(&org).set(entry).ok().expect("not built yet");
        self
    }

    /// The names of the chains the server runs.
    pub(crate) fn chains(&self) -> Vec<String> {
        self.chains.names()
    }

    /// Effective `max_depth` for `network` (respecting the `--multitenant`
    /// default cap when the DB row has `NULL`).
    pub(crate) fn max_depth(&self, network: &network::Network) -> Option<u64> {
        self.chains.config(network).max_depth
    }

    /// Signals that a new network was added so existing org containers
    /// register it on their next [`Self::get`].
    pub(super) fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// The server's shared container: every `enabled` network registered over
    /// the server's RPC nodes (`org_id IS NULL`) and [`ServerStores`]. Built
    /// once on first call. Takes a connection then: call holding none.
    ///
    /// # Errors
    ///
    /// The read; the next call tries again.
    pub(crate) async fn server(&self) -> error::Result<Arc<Container>> {
        let built = self.server.get_or_try_init(|| async {
            let networks = dsql::with_conn(&self.db, network::db::find_all).await?;
            let storage = ServerStores::storage(self.db.clone(), self.candles.clone());
            let container = Container::new(storage);
            for network in networks.iter().filter(|network| network.enabled) {
                self.chains.register_server(&container, network, &self.db);
            }
            Ok::<_, error::Error>(Arc::new(container))
        });
        built.await.cloned()
    }

    /// The container of `org`, a kept organization: built lazily on first call
    /// over [`Stores`] (org-scoped) and [`OrgTransport`] (org custom nodes
    /// falling back to the live server transport). Never enqueues an index
    /// job. If a new network was added since `org` was built, syncs it
    /// automatically. Takes a connection when building or syncing: call holding
    /// none.
    ///
    /// # Errors
    ///
    /// The read; the next call tries again.
    pub(crate) async fn get(&self, org: &OrgId) -> error::Result<Arc<OrgContainer>> {
        let cell = self.cell(org);
        let entry = cell
            .get_or_try_init(|| async {
                let server = self.server().await?;
                let gen_now = self.generation.load(Ordering::Acquire);
                let storage = Stores::storage(self.db.clone(), org.clone());
                let container = OrgContainer::new(storage);
                self.register_missing(org, &container, &server).await?;
                Ok::<_, error::Error>(Arc::new(OrgEntry {
                    container: Arc::new(container),
                    generation: AtomicU64::new(gen_now),
                    sync: AsyncMutex::new(()),
                }))
            })
            .await?
            .clone();

        let current_gen = self.generation.load(Ordering::Acquire);
        if entry.generation.load(Ordering::Acquire) < current_gen {
            let _guard = entry.sync.lock().await;
            let current_gen = self.generation.load(Ordering::Acquire);
            if entry.generation.load(Ordering::Acquire) < current_gen {
                let server = self.server().await?;
                self.register_missing(org, &entry.container, &server)
                    .await?;
                entry.generation.store(current_gen, Ordering::Release);
            }
        }

        Ok(entry.container.clone())
    }

    /// Loads the server's networks and `org`'s custom endpoints/routes, then
    /// registers every enabled network not yet present on `container`.
    async fn register_missing(
        &self,
        org: &OrgId,
        container: &OrgContainer,
        server: &Container,
    ) -> error::Result<()> {
        let (networks, custom_endpoints, custom_routes) = dsql::with_conn(&self.db, async |c| {
            let networks = network::db::find_all(c).await?;
            let endpoints = endpoint::db::find_all_of_org(c, org).await?;
            let routes = endpoint_route::db::find_all_of_org(c, org).await?;
            Ok::<_, error::Error>((networks, endpoints, routes))
        })
        .await?;
        let empty = Endpoints::default();
        for network in networks.iter().filter(|network| network.enabled) {
            let key = network.key();
            if container.transport(&key).is_ok() {
                continue;
            }
            let endpoints = custom_endpoints.get(&key).unwrap_or(&empty);
            let routes = custom_routes.get(&key).map(Vec::as_slice).unwrap_or(&[]);
            self.chains
                .register_org(container, server, network, endpoints, routes, &self.db);
        }
        Ok(())
    }

    /// Serializes endpoint/route DB writes and live transport reloads for one
    /// `(owner, network)` pair. Call after RPC verification, holding no DB
    /// connection.
    pub(super) async fn endpoint_lock(
        &self,
        owner: Option<&OrgId>,
        network: &base::Network,
    ) -> OwnedMutexGuard<()> {
        let key = (owner.cloned(), network.clone());
        let lock = {
            let locks = self
                .endpoint_locks
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            locks.get(&key).cloned()
        };
        let lock = match lock {
            Some(lock) => lock,
            None => {
                let mut locks = self
                    .endpoint_locks
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                locks.entry(key).or_default().clone()
            }
        };
        lock.lock_owned().await
    }

    /// Where `org`'s container is, or is being built.
    fn cell(&self, org: &OrgId) -> Arc<OnceCell<Arc<OrgEntry>>> {
        {
            let built = self.built.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(cell) = built.get(org) {
                return cell.clone();
            }
        }
        let mut built = self.built.write().unwrap_or_else(PoisonError::into_inner);
        built.entry(org.clone()).or_default().clone()
    }
}
