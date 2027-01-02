//! `/api/org/networks/{chain}/{network}/routes`: which methods of a network take
//! turns over which of its RPC nodes, and replacing them while the server
//! runs. Every other method goes to all the network's nodes, highest tip
//! first (`usecase::Transport`).

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
};
use serde::{Deserialize, Serialize};
use utoipa_axum::routes;

use crate::models::Session;

use super::networks::NetworkPath;
use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{NetworkName, Route, Routes, organization::OrgId},
    usecase::networks,
};
use error::Error;

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list, replace));
    });
    r.group([session], |r| {
        r.routes(routes!(list_all, replace_all));
    });
}

/// A network's routed methods.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = NetworkRoutes)]
struct RoutesResponse {
    network: NetworkName,
    /// By method; each one's nodes in failover order.
    routes: Vec<Route>,
}

#[scope::utoipa(
    get,
    path = "/api/org/networks/{chain}/{network}/routes",
    operation_id = "network_routes_list",
    summary = "List a network's routed methods",
    description = "Each routed method and the nodes taking turns serving it, round robin. \
        Every other method goes to the network's healthy node with the highest tip.",
    params(NetworkPath),
    responses(
        (status = 200, description = "The network's routes", body = RoutesResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The routes could not be read", body = Error)
    ),
    tag = "networks"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
) -> Result<Json<RoutesResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.routes:read");
    do_list(&state, Some(&org), path).await
}

#[scope::utoipa(
    get,
    path = "/api/networks/{chain}/{network}/routes",
    operation_id = "all_network_routes_list",
    summary = "List the server's routed methods of a network",
    description = "Each routed method over the server's shared RPC nodes.",
    params(NetworkPath),
    responses(
        (status = 200, description = "The server's routes", body = RoutesResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The routes could not be read", body = Error)
    ),
    tag = "networks"
)]
async fn list_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
) -> Result<Json<RoutesResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.routes:read");
    do_list(&state, None, path).await
}

async fn do_list(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NetworkPath,
) -> Result<Json<RoutesResponse>, Error> {
    let network = path.network();
    let routes = dsql::with_conn(&state.db, async |c| {
        networks::routes(c, owner, &network).await
    })
    .await?;
    Ok(Json(RoutesResponse {
        routes,
        network: network.into(),
    }))
}

/// `PUT /api/org/networks/{chain}/{network}/routes` body.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[schema(as = RpcRoutes)]
#[serde(deny_unknown_fields)]
struct RoutesRequest {
    /// Every route of the network; empty: none. A method appears once, over
    /// one or more of the network's node ids, each once.
    routes: Vec<Route>,
}

#[scope::utoipa(
    put,
    path = "/api/org/networks/{chain}/{network}/routes",
    operation_id = "network_routes_replace",
    summary = "Replace a network's routed methods",
    description = "Stores the routes, then sends each routed method round robin over its \
        nodes, and every other method to the healthy node with the highest tip. A routed \
        call failing retryably moves to the next node, then to the network's other nodes. \
        No node is asked.",
    params(NetworkPath),
    request_body = RoutesRequest,
    responses(
        (status = 200, description = "Routes stored and in use", body = RoutesResponse),
        (status = 400, description = "An empty method, a method routed twice, or a node that \
            is missing, repeated or of another network", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The routes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn replace(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    request: Result<Json<RoutesRequest>, JsonRejection>,
) -> Result<Json<RoutesResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.routes");
    do_replace(&state, Some(&org), path, request).await
}

#[scope::utoipa(
    put,
    path = "/api/networks/{chain}/{network}/routes",
    operation_id = "all_network_routes_replace",
    summary = "Replace the server's routed methods of a network",
    description = "Replaces the routed methods over the server's shared RPC nodes and \
        reloads its transport.",
    params(NetworkPath),
    request_body = RoutesRequest,
    responses(
        (status = 200, description = "Routes stored and in use", body = RoutesResponse),
        (status = 400, description = "An empty method, a method routed twice, or a node that \
            is missing, repeated or of another network", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The routes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn replace_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    request: Result<Json<RoutesRequest>, JsonRejection>,
) -> Result<Json<RoutesResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.routes");
    do_replace(&state, None, path, request).await
}

async fn do_replace(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NetworkPath,
    request: Result<Json<RoutesRequest>, JsonRejection>,
) -> Result<Json<RoutesResponse>, Error> {
    let Json(request) = request?;
    let routes = Routes::new(request.routes);
    routes.validate()?;
    let network = path.network();
    let routes = networks::replace_routes(&state.containers, owner, &network, routes);
    Ok(Json(RoutesResponse {
        routes: routes.await?,
        network: network.into(),
    }))
}
