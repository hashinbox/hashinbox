//! `GET /api/org/networks`: every configured network as an organization sees it
//! (metadata, assets, indexing, `served`, live tip, and only that
//! organization's own RPC nodes and routes — never the server's URLs or keys);
//! `GET /api/networks`: every configured network with the server's RPC nodes
//! and routes (endpoints included only when the caller holds
//! `com.hashinbox.networks.endpoints:read`);
//! `POST /api/networks`: add a network, registered at once.

use std::sync::Arc;

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use crate::models::{NetworkAsset, Session, network_asset::NetworkAssetKind};

use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{Network, organization::OrgId},
    usecase::networks::{self, Overview},
};
use error::Error;

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list));
    });
    r.group([session], |r| {
        r.routes(routes!(list_all, create));
    });
}

/// The network's tip as its nodes last told it.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
struct LiveTip {
    /// The highest tip its nodes last told, kept in memory (asked at most
    /// once per block time, by selection and indexing); the stored
    /// `index.tip` before any node told one. Always present, null: neither.
    #[schema(required)]
    live: Option<u64>,
}

/// One stored network, whether an enabled node can serve it, and its live tip.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = ConfiguredNetwork)]
struct NetworkResponse {
    #[serde(flatten)]
    network: Network,
    /// Whether the network currently has at least one enabled RPC node
    /// serving it (the server's or the organization's own).
    served: bool,
    tip: LiveTip,
}

impl From<Overview> for NetworkResponse {
    fn from(overview: Overview) -> Self {
        let stored = overview.network.index.as_ref().and_then(|index| index.tip);
        let tip = LiveTip {
            live: overview.tip.or(stored),
        };
        Self {
            network: overview.network,
            served: overview.served,
            tip,
        }
    }
}

/// Every stored network.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = NetworkList)]
struct ListResponse {
    /// Networks in chain, then name, order.
    networks: Vec<NetworkResponse>,
    /// Every chain this server runs, which `POST /api/networks` takes.
    chains: Vec<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/networks",
    operation_id = "networks_list",
    summary = "List every network as seen by the organization",
    description = "Every configured network: its row, assets, indexing (`index`), whether an \
        enabled node serves it (`served`), live tip (`tip.live`), and only this \
        organization's own RPC nodes and routes (empty when using the server's shared nodes; \
        the server's URLs and keys are never shown here).",
    responses(
        (status = 200, description = "Every network", body = ListResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The networks could not be read", body = Error)
    ),
    tag = "networks"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks:read");
    let networks = networks::overview_org(&state.containers, &org).await?;
    let networks = networks.into_iter().map(Into::into).collect();
    let chains = state.containers.chains();
    Ok(Json(ListResponse { networks, chains }))
}

#[scope::utoipa(
    get,
    path = "/api/networks",
    operation_id = "all_networks_list",
    summary = "List every network and the server's RPC nodes",
    description = "Every configured network: its row, assets, indexing (`index`), `served`, \
        `tip.live`, and the server's RPC nodes and routes. Because `com.hashinbox.networks:read` \
        covers `com.hashinbox.networks.endpoints:read`, callers with platform network read \
        access receive the server's endpoints; tenants use `/api/org/networks` instead.",
    responses(
        (status = 200, description = "Every network", body = ListResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The networks could not be read", body = Error)
    ),
    tag = "networks"
)]
async fn list_all(
    session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks:read");
    let networks = networks::overview_server(&state.containers).await?;
    let networks = networks.into_iter().map(Into::into).collect();
    let chains = state.containers.chains();
    Ok(Json(ListResponse { networks, chains }))
}

/// A new network's native currency.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct NativeAsset {
    /// Display symbol, such as `ETH`.
    ticker: String,
    /// Fractional digits between the display unit and the atomic unit.
    decimals: u32,
}

/// `POST /api/networks` body.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[schema(as = NewNetwork)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    /// A chain of `GET /api/networks`' `chains`.
    chain: String,
    /// The network's name: 1 to 64 of `a-z`, `0-9` and `-` (`my-devnet`).
    /// Bitcoin's names its network (`mainnet`, `testnet`, `signet`,
    /// `regtest`).
    network: String,
    /// The chain's own id of the network, as its nodes report it: the EVM
    /// chain id, the Solana or Tron genesis hash; null or empty for
    /// Bitcoin, which the name identifies.
    chain_id: Option<String>,
    /// Whether its coins are test coins.
    testnet: bool,
    /// The chain's block (slot) time, in milliseconds.
    block_time_ms: u64,
    /// Positions below the tip before a block counts as confirmed.
    confirmations: u64,
    native: NativeAsset,
}

impl From<CreateRequest> for Network {
    /// Enabled, no node, route or index yet; the chain's default settings.
    fn from(request: CreateRequest) -> Self {
        let chain_id = request.chain_id.map(|id| id.trim().to_owned());
        Self {
            chain: request.chain,
            network: request.network,
            chain_id: chain_id.filter(|id| !id.is_empty()),
            testnet: request.testnet,
            enabled: true,
            block_time_ms: request.block_time_ms,
            confirmations: request.confirmations,
            max_depth: None,
            explorer_address: None,
            explorer_transaction: None,
            settings: serde_json::json!({}),
            assets: vec![NetworkAsset {
                asset: "native".to_owned(),
                kind: NetworkAssetKind::Native,
                contract: None,
                ticker: request.native.ticker,
                decimals: request.native.decimals,
                display_decimals: None,
            }],
            routes: Vec::new(),
            index: None,
            endpoints: Default::default(),
        }
    }
}

#[scope::utoipa(
    post,
    path = "/api/networks",
    operation_id = "networks_create",
    summary = "Add a network",
    description = "Stores a network and its native currency in one write, checked by \
        its chain as a start reads it, then registers it at once, with no node: add its \
        RPC nodes with `POST /api/networks/{chain}/{network}/endpoints`, and it indexes \
        from then on.",
    request_body = CreateRequest,
    responses(
        (status = 201, description = "Stored and registered", body = NetworkResponse),
        (status = 400, description = "Malformed body, a name that is not a slug, an unknown \
            chain, or a network its chain refuses", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 409, description = "The network exists already", body = Error),
        (status = 503, description = "The network could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn create(
    session: Session,
    State(state): State<Arc<AppState>>,
    request: Result<Json<CreateRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<NetworkResponse>), Error> {
    scope::require!(session, "com.hashinbox.networks");
    let Json(request) = request?;
    let network = Network::from(request);
    network.validate()?;
    let network = networks::create(&state.containers, network).await?;
    Ok((
        StatusCode::CREATED,
        Json(NetworkResponse {
            network,
            served: false,
            tip: LiveTip { live: None },
        }),
    ))
}

/// The network a route acts on.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
pub(super) struct NetworkPath {
    /// Chain name, as `GET /api/org/networks` lists it.
    chain: String,
    /// Network name, as `GET /api/org/networks` lists it.
    network: String,
}

impl NetworkPath {
    /// The network it names.
    pub(super) fn network(&self) -> base::Network {
        base::Network::new(base::Chain::new(&self.chain), self.network.clone())
    }
}
