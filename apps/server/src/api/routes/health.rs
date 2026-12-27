//! `GET /health`: readiness and every indexed network's indexing.

use std::sync::Arc;

use axum::{Json, extract::State, http::StatusCode};
use serde::Serialize;
use utoipa_axum::routes;

use crate::{
    api::{AppState, group::Router},
    models::{Index, Network, NetworkName, network, organization::OrgId},
};

pub(super) fn routes(r: &mut Router) {
    r.routes(routes!(read));
}

/// One network's indexing.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, utoipa::ToSchema)]
struct NetworkHealth {
    /// The indexed chain and network.
    network: NetworkName,
    /// Its indexing; always present, null: no tip known and no index job
    /// reason yet.
    #[schema(required)]
    indexing: Option<Index>,
    /// How many of its RPC nodes are enabled; 0: no call can go out, its
    /// index job idles (its reason says so) and its payments wait.
    enabled_endpoints: usize,
}

impl From<Network> for NetworkHealth {
    fn from(network: Network) -> Self {
        Self {
            enabled_endpoints: network.endpoints.enabled(),
            network: network.key().into(),
            indexing: network.index,
        }
    }
}

/// The health of every indexed network.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = Report)]
struct ReadResponse {
    /// At least one network has an index, and no index job has a reason.
    ready: bool,
    /// Every indexed network.
    networks: Vec<NetworkHealth>,
}

impl From<Vec<Network>> for ReadResponse {
    fn from(networks: Vec<Network>) -> Self {
        let networks: Vec<NetworkHealth> = networks
            .into_iter()
            .filter(|network| network.enabled)
            .map(Into::into)
            .collect();
        let indexes = networks.iter().map(|network| network.indexing.as_ref());
        let indexed = indexes.clone().any(|index| index.is_some());
        let failing = indexes.flatten().any(|index| index.job_reason.is_some());
        let unserved = networks
            .iter()
            .any(|network| network.enabled_endpoints == 0);
        Self {
            ready: indexed && !failing && !unserved,
            networks,
        }
    }
}

#[utoipa::path(
    get,
    path = "/health",
    operation_id = "health_get",
    summary = "Read readiness and every indexed network's indexing",
    description = "Public readiness: ready when at least one network has an index, every \
        indexed network has an enabled RPC node, and no network's index job has a reason \
        (`job_reason`: it failed, or goes again because of it). Reads the stored networks of \
        organization `default`; no RPC.",
    responses(
        (status = 200, description = "Ready", body = ReadResponse),
        (status = 503, description = "Not ready", body = ReadResponse)
    ),
    tag = "health"
)]
async fn read(State(state): State<Arc<AppState>>) -> (StatusCode, Json<ReadResponse>) {
    // Public, so never an organization's but the one every server has: no
    // other's networks shown, and none of its nodes takes the server down.
    let org = OrgId::default_org();
    // A failed read is not ready.
    let networks = dsql::with_conn(&state.db, async |c| network::db::find_all(c, &org).await).await;
    let health = ReadResponse::from(networks.unwrap_or_default());
    let status = if health.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(health))
}
