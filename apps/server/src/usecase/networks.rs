//! Configured networks and their nodes (the server's `org_id IS NULL` and
//! optional per-organization custom nodes `org_id = <org>`). Stored networks
//! are registered into the server container and lazily into each
//! organization's container ([`Containers`]) by chain ([`Chains`]).

use std::collections::BTreeMap;

use base::{InfoClient, NetworkConfig, NodeInfo, ServiceFactory};
use dsql::Conn;
use error::{Context as _, Error, Kind, ResultExt as _, bail, ensure};
use tasks::Worker as _;

use super::{
    Open, OrgTransport, Served as _, Transport,
    containers::{Container, Containers, OrgContainer},
    now,
    workers::index::{Index, Target},
};
use crate::{
    db::Db,
    models::{
        EndpointFailure, Endpoints, Network, Route, Routes, RpcEndpoints, endpoint,
        endpoint_failure, endpoint_route, network, organization::OrgId,
    },
};

/// Default `max_depth` caps enforced under `--multitenant` when `network.max_depth`
/// is `NULL`, preventing one tenant's deep backfill from stalling the shared
/// server indexer for other organizations (Q1 Option B).
const MULTITENANT_BITCOIN_MAX_DEPTH: u64 = 1_008;
const MULTITENANT_TRON_MAX_DEPTH: u64 = 28_800;

/// Loads `endpoints` and `routes` into `network`'s transport on `container`.
///
/// # Errors
///
/// A network that is not registered, or what the transport refuses.
pub(crate) fn load_server(
    container: &Container,
    network: &base::Network,
    endpoints: &Endpoints,
    routes: &[Route],
) -> error::Result<()> {
    container.transport(network)?.load(endpoints, routes)
}

/// Loads an organization's custom `endpoints` and `routes` into `network`'s
/// [`OrgTransport`] on `container`.
///
/// # Errors
///
/// A network that is not registered, or what the transport refuses.
pub(crate) fn load_org(
    container: &OrgContainer,
    network: &base::Network,
    endpoints: &Endpoints,
    routes: &[Route],
) -> error::Result<()> {
    container.transport(network)?.load(endpoints, routes)
}

/// Every chain the server runs, by name: how a network of it is checked and
/// registered, without naming its types (main names them, once).
#[derive(Default)]
pub(crate) struct Chains {
    mounts: Vec<Mount>,
    multitenant: bool,
    policy: rpc::Policy,
}

/// Parameters shared when building and loading a network's transport nodes.
struct NodeSetup<'a> {
    endpoints: &'a Endpoints,
    routes: &'a [Route],
    db: Db,
    open: Open,
    policy: rpc::Policy,
}

/// One chain of [`Chains`].
struct Mount {
    chain: base::Chain,
    /// Its config read as the chain reads it (`F::new`), asking no node.
    check: fn(&NetworkConfig) -> error::Result<()>,
    /// Registers a network on the server container over its shared [`Transport`].
    register_server: fn(&Container, NetworkConfig, NodeSetup<'_>),
    /// Registers a per-organization network over an [`OrgTransport`] whose
    /// fallback is the server container's live [`Transport`].
    register_org: fn(&OrgContainer, NetworkConfig, Transport, NodeSetup<'_>),
    /// Each node's transport.
    open: Open,
}

impl Chains {
    /// Sets whether multitenant defaults (such as `max_depth` backfill caps on
    /// Bitcoin and Tron when DB `max_depth` is `NULL`) apply.
    #[must_use]
    pub(crate) const fn with_multitenant(mut self, multitenant: bool) -> Self {
        self.multitenant = multitenant;
        self
    }

    /// Sets the outbound address policy applied to every RPC transport built
    /// here (`Policy::Public` under `--multitenant`, `Policy::Any` self-hosted).
    #[must_use]
    pub(crate) const fn with_policy(mut self, policy: rpc::Policy) -> Self {
        self.policy = policy;
        self
    }

    /// `F::CHAIN` added: its nodes JSON-RPC over HTTP, read by `I`, its
    /// networks built by `F`.
    #[must_use]
    pub(crate) fn with<I: InfoClient + 'static, F: ServiceFactory>(self) -> Self {
        self.over::<I, F>(super::nodes::http)
    }

    /// [`Self::with`], each node's transport `open`'s.
    #[must_use]
    pub(crate) fn over<I: InfoClient + 'static, F: ServiceFactory>(mut self, open: Open) -> Self {
        self.mounts.push(Mount {
            chain: F::CHAIN,
            check: check::<F>,
            register_server: register_server::<I, F>,
            register_org: register_org::<I, F>,
            open,
        });
        self
    }

    /// The chains' names, in the order added.
    pub(crate) fn names(&self) -> Vec<String> {
        self.mounts
            .iter()
            .map(|mount| mount.chain.to_string())
            .collect()
    }

    /// Effective `base::NetworkConfig` for `network`: applies the multitenant
    /// default `max_depth` cap on Bitcoin/Tron when DB `max_depth` is `None`.
    pub(crate) fn config(&self, network: &Network) -> NetworkConfig {
        let mut config = NetworkConfig::from(network);
        if self.multitenant && config.max_depth.is_none() {
            config.max_depth = match network.chain.as_str() {
                "bitcoin" => Some(MULTITENANT_BITCOIN_MAX_DEPTH.max(config.confirmations)),
                "tron" => Some(MULTITENANT_TRON_MAX_DEPTH.max(config.confirmations)),
                _ => None,
            };
        }
        config
    }

    /// Registers `network` into the server container over its shared nodes.
    pub(crate) fn register_server(&self, container: &Container, network: &Network, db: &Db) {
        if let Some(mount) = self.mount(&network.chain) {
            let config = self.config(network);
            let setup = NodeSetup {
                endpoints: &network.endpoints,
                routes: &network.routes,
                db: db.clone(),
                open: mount.open,
                policy: self.policy,
            };
            (mount.register_server)(container, config, setup);
        }
    }

    /// Registers `network` into an organization's container over its custom
    /// nodes with live fallback to `server`'s transport.
    pub(crate) fn register_org(
        &self,
        container: &OrgContainer,
        server: &Container,
        network: &Network,
        endpoints: &Endpoints,
        routes: &[Route],
        db: &Db,
    ) {
        let Some(mount) = self.mount(&network.chain) else {
            return;
        };
        let Ok(fallback) = server.transport(&network.key()) else {
            return;
        };
        let config = self.config(network);
        let setup = NodeSetup {
            endpoints,
            routes,
            db: db.clone(),
            open: mount.open,
            policy: self.policy,
        };
        (mount.register_org)(container, config, (*fallback).clone(), setup);
    }

    /// The chain named `chain`; none: not run here.
    fn mount(&self, chain: &str) -> Option<&Mount> {
        self.mounts
            .iter()
            .find(|mount| mount.chain.as_str() == chain)
    }
}

/// `config` read by `F`.
fn check<F: ServiceFactory>(config: &NetworkConfig) -> error::Result<()> {
    F::new(config)?;
    Ok(())
}

/// Registers a network on the server container over a server [`Transport`].
fn register_server<I: InfoClient + 'static, F: ServiceFactory>(
    container: &Container,
    config: NetworkConfig,
    setup: NodeSetup<'_>,
) {
    let transport = Transport::new_server::<I>(&config, setup.db, setup.open, setup.policy);
    let _ = transport.load(setup.endpoints, setup.routes);
    container.register::<F>(config, transport);
}

/// Registers a per-organization network over an [`OrgTransport`].
fn register_org<I: InfoClient + 'static, F: ServiceFactory>(
    container: &OrgContainer,
    config: NetworkConfig,
    fallback: Transport,
    setup: NodeSetup<'_>,
) {
    let custom = Transport::new::<I>(&config, setup.db, setup.open, setup.policy);
    let _ = custom.load(setup.endpoints, setup.routes);
    let transport = OrgTransport::new(custom, fallback);
    container.register::<F>(config, transport);
}

/// Stores `network` (its row and assets, no node yet; validated by the
/// caller, [`Network::validate`]), registers it on the server container,
/// bumps the container generation so org containers pick it up, and enqueues
/// its single server index job.
///
/// # Errors
///
/// Invalid for a chain not run here or a network its chain refuses; already
/// exists for a stored chain and name; the store.
pub(crate) async fn create(containers: &Containers, network: Network) -> Result<Network, Error> {
    let chains = &containers.chains;
    let Some(mount) = chains.mount(&network.chain) else {
        let known = chains.names().join(", ");
        bail!(
            InvalidArgument,
            field = "chain",
            "unknown chain {}; this server runs {known}",
            network.chain
        );
    };
    (mount.check)(&chains.config(&network))?;
    let server = containers.server().await?;
    let stored = dsql::with_conn(&containers.db, async |c| {
        let insert = dsql::begin(c, async |tx| network::db::insert(tx, &network).await);
        ensure!(insert.await?, AlreadyExists, "the network exists already");
        network::db::get(c, &network.key()).await.optional()
    });
    let stored = stored.await?.unwrap_or(network);
    chains.register_server(&server, &stored, &containers.db);
    containers.bump_generation();
    if stored.enabled {
        Index::enqueue(&containers.queue, &Target::new(&stored.key())).await?;
    }
    Ok(stored)
}

/// What the node at `endpoint` reports (its chain id and tip), asked once
/// through `network`'s reader for `owner` (`None`: server, `Some`: org);
/// nothing is stored.
///
/// # Errors
///
/// Not found for an unconfigured network; invalid for a malformed URL, a
/// node that fails or one serving another chain (its chain id said).
pub(crate) async fn test_endpoint(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
    endpoint: &rpc::Endpoint,
) -> Result<NodeInfo, Error> {
    let info = match owner {
        Some(org) => {
            let container = containers.get(org).await?;
            container.transport(network)?.verify(endpoint).await
        }
        None => {
            let server = containers.server().await?;
            server.transport(network)?.verify(endpoint).await
        }
    };
    info.with_kind(Kind::InvalidArgument)
}

/// A network's nodes as stored, in failover order, each with its state.
pub(crate) struct Nodes {
    pub(crate) network: base::Network,
    pub(crate) endpoints: Endpoints,
}

/// One network's overview item: stored fields, live tip, and whether at least
/// one enabled node can currently serve it.
pub(crate) struct Overview {
    pub(crate) network: Network,
    pub(crate) tip: Option<u64>,
    pub(crate) served: bool,
}

/// Every configured network for `/api/networks`, with the server's RPC nodes,
/// live tip, and `served` flag.
///
/// # Errors
///
/// The read.
pub(crate) async fn overview_server(containers: &Containers) -> Result<Vec<Overview>, Error> {
    let networks = dsql::with_conn(&containers.db, network::db::find_all).await?;
    let server = containers.server().await?;
    let known = networks.into_iter().map(|network| {
        let server = server.clone();
        async move {
            let key = network.key();
            let (tip, served) = match server.transport(&key) {
                Ok(transport) => (transport.known_tip().await, !transport.has_no_node()),
                Err(_) => (None, network.endpoints.enabled() > 0),
            };
            Overview {
                network,
                tip,
                served,
            }
        }
    });
    Ok(futures_util::future::join_all(known).await)
}

/// Every configured network as seen by `org` on `/api/org/networks`: replaces
/// the server's RPC nodes/routes with ONLY `org`'s own custom rows (`[]` when
/// none), never exposing `org_id IS NULL` URLs/keys, while setting `served`
/// from whether either the server or `org` has an enabled node.
///
/// # Errors
///
/// The read.
pub(crate) async fn overview_org(
    containers: &Containers,
    org: &OrgId,
) -> Result<Vec<Overview>, Error> {
    let (networks, mut custom_endpoints, mut custom_routes) =
        dsql::with_conn(&containers.db, async |c| {
            dsql::read(c, async |tx| {
                let networks = network::db::find_all(tx).await?;
                let endpoints = endpoint::db::find_all_of_org(tx, org).await?;
                let routes = endpoint_route::db::find_all_of_org(tx, org).await?;
                Ok::<_, error::Error>((networks, endpoints, routes))
            })
            .await
        })
        .await?;
    let server = containers.server().await?;
    let org_container = if custom_endpoints.is_empty() {
        None
    } else {
        Some(containers.get(org).await?)
    };
    let known = networks.into_iter().map(|mut network| {
        let key = network.key();
        let server_enabled = network.endpoints.enabled() > 0;
        let endpoints = custom_endpoints.remove(&key).unwrap_or_default();
        let routes = custom_routes.remove(&key).unwrap_or_default();
        let org_enabled = endpoints.enabled() > 0;
        // Replace server nodes/routes unconditionally: never leak `org_id IS NULL`.
        network.endpoints = endpoints;
        network.routes = routes;
        let server = server.clone();
        let org_container = org_container.clone();
        async move {
            let tip = match org_container
                .as_ref()
                .and_then(|container| container.transport(&key).ok())
            {
                Some(transport) => transport.known_tip().await,
                None => match server.transport(&key) {
                    Ok(transport) => transport.known_tip().await,
                    Err(_) => None,
                },
            };
            let served = match org_container
                .as_ref()
                .and_then(|container| container.transport(&key).ok())
            {
                Some(transport) => !transport.has_no_node(),
                None => match server.transport(&key) {
                    Ok(transport) => !transport.has_no_node(),
                    Err(_) => server_enabled || org_enabled,
                },
            };
            Overview {
                network,
                tip,
                served,
            }
        }
    });
    Ok(futures_util::future::join_all(known).await)
}

/// `network`'s stored nodes for `owner` (`None`: server, `Some`: org),
/// each with its state.
///
/// # Errors
///
/// Not found for a network not stored; the read.
pub(crate) async fn endpoints(
    conn: &mut Conn,
    owner: Option<&OrgId>,
    network: &base::Network,
) -> Result<Nodes, Error> {
    // Confirm the network exists first (404 when not configured).
    let stored = network::db::get(conn, network).await?;
    let endpoints = match owner {
        None => stored.endpoints,
        Some(org) => endpoint::db::find_of(conn, Some(org), network).await?,
    };
    Ok(Nodes {
        network: network.clone(),
        endpoints,
    })
}

/// `network`'s stored routes for `owner` (`None`: server, `Some`: org).
///
/// # Errors
///
/// Not found for a network not stored; the read.
pub(crate) async fn routes(
    conn: &mut Conn,
    owner: Option<&OrgId>,
    network: &base::Network,
) -> Result<Vec<Route>, Error> {
    let stored = network::db::get(conn, network).await?;
    match owner {
        None => Ok(stored.routes),
        Some(org) => Ok(endpoint_route::db::find_of(conn, Some(org), network).await?),
    }
}

/// `network`'s stored nodes for `owner`, in failover order; empty if none.
///
/// # Errors
///
/// The read.
pub(crate) async fn stored(
    conn: &mut Conn,
    owner: Option<&OrgId>,
    network: &base::Network,
) -> Result<Endpoints, Error> {
    Ok(endpoint::db::find_of(conn, owner, network).await?)
}

/// Appends `added` after `owner`'s nodes on `network`: each asked first, then
/// the list read, merged and stored in one transaction, and loaded live.
///
/// # Errors
///
/// Invalid for a list above 16 nodes, or a node that fails or serves
/// another chain; the store.
pub(crate) async fn add_endpoints(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
    added: Vec<rpc::Endpoint>,
) -> Result<Nodes, Error> {
    verify(containers, owner, network, &added).await?;
    let _guard = containers.endpoint_lock(owner, network).await;
    dsql::with_conn(&containers.db, async |c| {
        dsql::begin(c, async |tx| {
            let mut nodes = stored(tx, owner, network).await?.urls();
            nodes.extend(added);
            let nodes = RpcEndpoints::new(nodes);
            nodes.validate()?;
            endpoint::db::upsert(tx, owner, network, &nodes).await
        })
        .await
    })
    .await?;
    connected(containers, owner, network).await
}

/// Makes `nodes` `owner`'s list on `network`: each asked first, then stored
/// and loaded live.
///
/// # Errors
///
/// Invalid for a node that fails or serves another chain; the store.
pub(crate) async fn replace_endpoints(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
    nodes: RpcEndpoints,
) -> Result<Nodes, Error> {
    verify(containers, owner, network, nodes.nodes()).await?;
    let _guard = containers.endpoint_lock(owner, network).await;
    dsql::with_conn(&containers.db, async |c| {
        dsql::begin(c, async |tx| {
            endpoint::db::upsert(tx, owner, network, &nodes).await
        })
        .await
    })
    .await?;
    connected(containers, owner, network).await
}

/// Appends each of `added` after `owner`'s nodes on its network, all or none.
///
/// # Errors
///
/// As [`add_endpoints`], for any of the networks.
pub(crate) async fn add_endpoints_each(
    containers: &Containers,
    owner: Option<&OrgId>,
    added: Vec<(base::Network, rpc::Endpoint)>,
) -> Result<Vec<Nodes>, Error> {
    let mut lists: BTreeMap<base::Network, Vec<rpc::Endpoint>> = BTreeMap::new();
    for (network, endpoint) in added {
        verify(containers, owner, &network, std::slice::from_ref(&endpoint)).await?;
        lists.entry(network).or_default().push(endpoint);
    }
    // Acquire per-network locks in deterministic `BTreeMap` key order to
    // prevent AB-BA deadlocks across concurrent multi-network batches.
    let mut _guards = Vec::with_capacity(lists.len());
    for network in lists.keys() {
        _guards.push(containers.endpoint_lock(owner, network).await);
    }
    dsql::with_conn(&containers.db, async |c| {
        dsql::begin(c, async |tx| {
            for (network, added) in &lists {
                let mut nodes = stored(tx, owner, network).await?.urls();
                nodes.extend(added.iter().cloned());
                let nodes = RpcEndpoints::new(nodes);
                nodes.validate()?;
                endpoint::db::upsert(tx, owner, network, &nodes).await?;
            }
            Ok::<_, error::Error>(())
        })
        .await
    })
    .await?;
    let mut networks = Vec::new();
    for network in lists.keys() {
        networks.push(connected(containers, owner, network).await?);
    }
    Ok(networks)
}

/// Removes node `id` of `owner` on `network` and its routes. Server
/// networks (`owner == None`) must keep at least one node; an organization's
/// custom override (`owner == Some`) may remove its last node to fall back
/// cleanly to the server's shared nodes.
///
/// # Errors
///
/// Not found for an unconfigured network or no such node; failed
/// precondition for a server network's last node; the store.
pub(crate) async fn remove_endpoint(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
    id: i64,
) -> Result<Nodes, Error> {
    ensure_configured(containers, owner, network).await?;
    let _guard = containers.endpoint_lock(owner, network).await;
    dsql::with_conn(&containers.db, async |c| {
        dsql::begin(c, async |tx| {
            let nodes = stored(tx, owner, network).await?;
            ensure!(
                nodes.iter().any(|node| node.id == id),
                NotFound,
                "no such node"
            );
            if owner.is_none() {
                ensure!(
                    nodes.len() > 1,
                    FailedPrecondition,
                    "a network keeps at least one node"
                );
            }
            let kept: Vec<rpc::Endpoint> = nodes
                .iter()
                .filter(|node| node.id != id)
                .map(|node| node.url.clone())
                .collect();
            if kept.is_empty() {
                endpoint::db::delete_all(tx, owner, network).await?;
                Ok(())
            } else {
                let nodes = RpcEndpoints::new(kept);
                nodes.validate()?;
                endpoint::db::upsert(tx, owner, network, &nodes).await
            }
        })
        .await
    })
    .await?;
    connected(containers, owner, network).await
}

/// Enables (`enabled`) or disables node `id` of `owner` on `network` by hand.
///
/// # Errors
///
/// Not found for an unconfigured network or no such node; the store.
pub(crate) async fn set_endpoint_state(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
    id: i64,
    enabled: bool,
    reason: Option<String>,
) -> Result<Nodes, Error> {
    ensure_configured(containers, owner, network).await?;
    let _guard = containers.endpoint_lock(owner, network).await;
    let reason = reason.unwrap_or_else(|| "by hand".to_owned());
    let record = if enabled {
        EndpointFailure::enabled(id, now(), reason.clone())
    } else {
        EndpointFailure::manual(id, now(), reason.clone())
    };
    dsql::with_conn(&containers.db, async |c| {
        let nodes = stored(c, owner, network).await?;
        ensure!(
            nodes.iter().any(|node| node.id == id),
            NotFound,
            "no such node"
        );
        endpoint_failure::db::insert(c, &record).await?;
        Ok::<_, Error>(())
    })
    .await?;
    let label = super::network_label(network);
    if enabled {
        tracing::info!(target: crate::events::ENDPOINT_ENABLED, network = label, node = id, reason);
    } else {
        tracing::info!(
            target: crate::events::ENDPOINT_DISABLED,
            network = label,
            node = id,
            kind = "manual",
            reason
        );
    }
    connected(containers, owner, network).await
}

/// Ensures `network` is configured on the relevant container.
async fn ensure_configured(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
) -> Result<(), Error> {
    match owner {
        Some(org) => {
            containers.get(org).await?.service(network)?;
        }
        None => {
            containers.server().await?.service(network)?;
        }
    }
    Ok(())
}

/// Asks each of `endpoints` which chain it serves and its tip, once, before
/// anything is stored. Holds no connection.
async fn verify(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
    endpoints: &[rpc::Endpoint],
) -> Result<(), Error> {
    for (index, endpoint) in endpoints.iter().enumerate() {
        test_endpoint(containers, owner, network, endpoint)
            .await
            .context(format_args!("node {index}"))?;
    }
    Ok(())
}

/// Reloads `owner`'s nodes and routes on `network` into its live transport.
/// When `owner` is `None` (server nodes) and the network has an enabled node
/// again, wakes the single server index job.
async fn connected(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
) -> Result<Nodes, Error> {
    let (endpoints, routes) = dsql::with_conn(&containers.db, async |c| {
        network::db::get(c, network).await?;
        let endpoints = endpoint::db::find_of(c, owner, network).await?;
        let routes = endpoint_route::db::find_of(c, owner, network).await?;
        Ok::<_, Error>((endpoints, routes))
    })
    .await?;
    match owner {
        None => {
            let server = containers.server().await?;
            load_server(&server, network, &endpoints, &routes)?;
            // A network with an enabled server node again indexes again: its
            // index job stopped (`Ack::Idle`) when its last node went.
            if server.has_node(network) {
                Index::enqueue(&containers.queue, &Target::new(network)).await?;
            }
        }
        Some(org) => {
            let container = containers.get(org).await?;
            load_org(&container, network, &endpoints, &routes)?;
        }
    }
    Ok(Nodes {
        network: network.clone(),
        endpoints,
    })
}

/// Makes `routes` (each valid) `owner`'s routed methods on `network`: checked
/// strictly against `owner`'s own endpoints (preventing cross-tenant or
/// server endpoint hijacking) and stored in one transaction, then loaded live.
///
/// # Errors
///
/// Not found for an unconfigured network; invalid for a node not owned by
/// `owner` on `network`; the store.
pub(crate) async fn replace_routes(
    containers: &Containers,
    owner: Option<&OrgId>,
    network: &base::Network,
    routes: Routes,
) -> Result<Vec<Route>, Error> {
    ensure_configured(containers, owner, network).await?;
    let _guard = containers.endpoint_lock(owner, network).await;
    let (endpoints, routes) = dsql::with_conn(&containers.db, async |c| {
        dsql::begin(c, async |tx| {
            let endpoints = stored(tx, owner, network).await?;
            routes.within(&endpoints)?;
            endpoint_route::db::update(tx, &endpoints.ids(), &routes).await
        })
        .await?;
        let endpoints = endpoint::db::find_of(c, owner, network).await?;
        let routes = endpoint_route::db::find_of(c, owner, network).await?;
        Ok::<_, Error>((endpoints, routes))
    })
    .await?;
    match owner {
        None => {
            let server = containers.server().await?;
            load_server(&server, network, &endpoints, &routes)?;
        }
        Some(org) => {
            let container = containers.get(org).await?;
            load_org(&container, network, &endpoints, &routes)?;
        }
    }
    Ok(routes)
}
