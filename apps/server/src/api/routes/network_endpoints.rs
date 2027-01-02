//! `/api/org/networks/{chain}/{network}/endpoints`: a network's RPC nodes, and
//! changing them while the server runs: add, replace the list (which also
//! reorders it), or remove one by id; `POST /api/org/networks/endpoints` adds
//! nodes to several networks at once. A node is one URL; what a provider
//! needs (keys, headers) is written into it. A change is stored, then every
//! later call of the network goes to the new list and its routes. A node
//! kept by URL keeps its id and routes; a removed one leaves its routes.
//! A node is disabled or enabled by hand (`PUT …/{id}/state`), and what
//! disabled or enabled it is listed (`GET …/{id}/failures`).

use dsql::Paged as _;
use std::sync::Arc;

use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use error::{Error, ensure};

use crate::models::Session;

use super::networks::NetworkPath;
use crate::api::IndexParams;
use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{
        Endpoint, EndpointFailure, EndpointFailures, Endpoints, NetworkName, RpcEndpoints,
        endpoint_failure, organization::OrgId,
    },
    usecase::networks::{self, Nodes},
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list, add, replace));
        r.routes(routes!(add_many));
        r.routes(routes!(test));
        r.routes(routes!(remove));
        r.routes(routes!(set_state));
        r.routes(routes!(list_failures));
    });
    r.group([session], |r| {
        r.routes(routes!(list_all, add_all, replace_all));
        r.routes(routes!(add_many_all));
        r.routes(routes!(test_all));
        r.routes(routes!(remove_all));
        r.routes(routes!(set_state_all));
        r.routes(routes!(list_failures_all));
    });
}

/// A network's nodes.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = NetworkEndpoints)]
struct EndpointsResponse {
    network: NetworkName,
    /// Its nodes as stored, in failover order.
    #[schema(value_type = Vec<Endpoint>)]
    endpoints: Endpoints,
}

impl From<Nodes> for EndpointsResponse {
    fn from(nodes: Nodes) -> Self {
        Self {
            network: nodes.network.into(),
            endpoints: nodes.endpoints,
        }
    }
}

#[scope::utoipa(
    get,
    path = "/api/org/networks/{chain}/{network}/endpoints",
    operation_id = "network_endpoints_list",
    summary = "List a network's RPC nodes",
    description = "Its stored nodes in stored order: each one's id, URL (as `PUT` takes it) \
        and position, its calls (`stats`, each written as it finishes) and, while disabled, \
        the record that disabled it (`disabled`: its kind and why; null: enabled).",
    params(NetworkPath),
    responses(
        (status = 200, description = "The network's nodes", body = EndpointsResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The nodes could not be read", body = Error)
    ),
    tag = "networks"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.endpoints:read");
    do_list(&state, Some(&org), path).await
}

#[scope::utoipa(
    get,
    path = "/api/networks/{chain}/{network}/endpoints",
    operation_id = "all_network_endpoints_list",
    summary = "List the server's RPC nodes of a network",
    description = "The server's shared RPC nodes in failover order.",
    params(NetworkPath),
    responses(
        (status = 200, description = "The server's RPC nodes", body = EndpointsResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The nodes could not be read", body = Error)
    ),
    tag = "networks"
)]
async fn list_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.endpoints:read");
    do_list(&state, None, path).await
}

async fn do_list(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NetworkPath,
) -> Result<Json<EndpointsResponse>, Error> {
    let nodes = dsql::with_conn(&state.db, async |c| {
        networks::endpoints(c, owner, &path.network()).await
    })
    .await?;
    Ok(Json(nodes.into()))
}

/// `POST` and `PUT /api/org/networks/{chain}/{network}/endpoints` body.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[schema(as = RpcNodes)]
#[serde(deny_unknown_fields)]
struct NodesRequest {
    /// One to 16 distinct node URLs, in failover order. A URL carries everything:
    /// userinfo (HTTP Basic), query keys, a key in the path,
    /// `header.<Name>=value` parameters sent as headers, and `rpc.` settings
    /// (`timeout_ms`, `max_request_bytes`, `max_response_bytes`, `max_batch`,
    /// `rps`: most calls a second, e.g. `3.5`; a request waits for its turn).
    #[schema(min_items = 1, max_items = 16)]
    endpoints: Vec<String>,
}

impl NodesRequest {
    /// Checks an add, reading nothing: one node or more. A replace is
    /// checked whole as the list it makes ([`RpcEndpoints::validate`]).
    pub(crate) fn validate(&self) -> Result<(), Error> {
        ensure!(
            !self.endpoints.is_empty(),
            InvalidArgument,
            field = "endpoints",
            "add 1 to 16 nodes at once"
        );
        Ok(())
    }

    /// The nodes, in order.
    fn nodes(self) -> Vec<rpc::Endpoint> {
        self.endpoints.into_iter().map(rpc::Endpoint::new).collect()
    }
}

#[scope::utoipa(
    post,
    path = "/api/org/networks/{chain}/{network}/endpoints",
    operation_id = "network_endpoints_create",
    summary = "Add RPC nodes to a network",
    description = "Appends the nodes after the network's current ones, stores the list, then \
        sends every later call of the network to it.",
    params(NetworkPath),
    request_body = NodesRequest,
    responses(
        (status = 200, description = "Nodes stored and in use", body = EndpointsResponse),
        (status = 400, description = "Malformed node, a list above 16 nodes, or a node that \
            fails or serves another chain", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The nodes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn add(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    request: Result<Json<NodesRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.endpoints");
    do_add(&state, Some(&org), path, request).await
}

#[scope::utoipa(
    post,
    path = "/api/networks/{chain}/{network}/endpoints",
    operation_id = "all_network_endpoints_create",
    summary = "Add server RPC nodes to a network",
    description = "Appends nodes to the server's shared RPC list for the network and \
        reloads its transport.",
    params(NetworkPath),
    request_body = NodesRequest,
    responses(
        (status = 200, description = "Nodes stored and in use", body = EndpointsResponse),
        (status = 400, description = "Malformed node, a list above 16 nodes, or a node that \
            fails or serves another chain", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The nodes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn add_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    request: Result<Json<NodesRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.endpoints");
    do_add(&state, None, path, request).await
}

async fn do_add(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NetworkPath,
    request: Result<Json<NodesRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    let Json(request) = request?;
    request.validate()?;
    let (containers, network) = (&state.containers, path.network());
    let nodes = networks::add_endpoints(containers, owner, &network, request.nodes()).await?;
    Ok(Json(nodes.into()))
}

#[scope::utoipa(
    put,
    path = "/api/org/networks/{chain}/{network}/endpoints",
    operation_id = "network_endpoints_replace",
    summary = "Replace an organization's custom RPC nodes",
    description = "Stores the organization's custom RPC nodes for this network, then sends \
        this organization's later wallet reads and broadcasts to them (the healthy node with \
        the highest tip first, then the others in order); shared indexing always runs on the \
        server's nodes. Each node is asked its chain and tip once before storing. A URL \
        already stored keeps its id, routes and state; one left out is removed with its routes.",
    params(NetworkPath),
    request_body = NodesRequest,
    responses(
        (status = 200, description = "Nodes stored and in use", body = EndpointsResponse),
        (status = 400, description = "Malformed node list, or a node that fails or serves \
            another chain", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The nodes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn replace(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    request: Result<Json<NodesRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.endpoints");
    do_replace(&state, Some(&org), path, request).await
}

#[scope::utoipa(
    put,
    path = "/api/networks/{chain}/{network}/endpoints",
    operation_id = "all_network_endpoints_replace",
    summary = "Replace the server's RPC nodes of a network",
    description = "Replaces the server's shared RPC nodes for the network and reloads its \
        transport.",
    params(NetworkPath),
    request_body = NodesRequest,
    responses(
        (status = 200, description = "Nodes stored and in use", body = EndpointsResponse),
        (status = 400, description = "Malformed node list, or a node that fails or serves \
            another chain", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error),
        (status = 503, description = "The nodes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn replace_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    request: Result<Json<NodesRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.endpoints");
    do_replace(&state, None, path, request).await
}

async fn do_replace(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NetworkPath,
    request: Result<Json<NodesRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    let Json(request) = request?;
    let nodes = RpcEndpoints::new(request.nodes());
    nodes.validate()?;
    let (containers, network) = (&state.containers, path.network());
    let nodes = networks::replace_endpoints(containers, owner, &network, nodes).await?;
    Ok(Json(nodes.into()))
}

/// `POST /api/org/networks/{chain}/{network}/endpoints/test` body.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[schema(as = RpcNodeTest)]
#[serde(deny_unknown_fields)]
struct TestRequest {
    /// The node's URL, written as `endpoints` writes one.
    url: String,
}

/// What a node reports about itself.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = RpcNodeInfo)]
struct TestResponse {
    /// The chain it serves, as the network's `chain_id` writes it (EVM
    /// chain id, Solana or Tron genesis hash), or its name for Bitcoin: the
    /// network's.
    chain_id: String,
    /// Its newest block (or slot).
    tip: u64,
}

#[scope::utoipa(
    post,
    path = "/api/org/networks/{chain}/{network}/endpoints/test",
    operation_id = "network_endpoint_test",
    summary = "Test an RPC node against a network, without adding it",
    description = "Asks the node its chain and tip once, as adding it would, and answers \
        them; nothing is stored. A node that fails, or serves another chain, is refused \
        with why (its chain id said).",
    params(NetworkPath),
    request_body = TestRequest,
    responses(
        (status = 200, description = "The node serves this network", body = TestResponse),
        (status = 400, description = "Malformed URL, or a node that fails or serves another \
            chain", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error)
    ),
    tag = "networks"
)]
async fn test(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    request: Result<Json<TestRequest>, JsonRejection>,
) -> Result<Json<TestResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.endpoints");
    do_test(&state, Some(&org), path, request).await
}

#[scope::utoipa(
    post,
    path = "/api/networks/{chain}/{network}/endpoints/test",
    operation_id = "all_network_endpoint_test",
    summary = "Test a server RPC node against a network, without adding it",
    description = "Asks the node its chain and tip once, as adding a server node would; \
        nothing is stored.",
    params(NetworkPath),
    request_body = TestRequest,
    responses(
        (status = 200, description = "The node serves this network", body = TestResponse),
        (status = 400, description = "Malformed URL, or a node that fails or serves another \
            chain", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Network is not configured", body = Error)
    ),
    tag = "networks"
)]
async fn test_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    request: Result<Json<TestRequest>, JsonRejection>,
) -> Result<Json<TestResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.endpoints");
    do_test(&state, None, path, request).await
}

async fn do_test(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NetworkPath,
    request: Result<Json<TestRequest>, JsonRejection>,
) -> Result<Json<TestResponse>, Error> {
    let Json(request) = request?;
    let endpoint = rpc::Endpoint::new(request.url);
    let info =
        networks::test_endpoint(&state.containers, owner, &path.network(), &endpoint).await?;
    Ok(Json(TestResponse {
        chain_id: info.chain_id,
        tip: info.tip,
    }))
}

/// One node to add, and its network.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct NetworkNode {
    chain: String,
    network: String,
    /// The node's URL, written as `endpoints` writes one.
    endpoint: String,
}

/// `POST /api/org/networks/endpoints` body.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[schema(as = RpcAdditions)]
#[serde(deny_unknown_fields)]
struct AddManyRequest {
    /// Nodes to append, each after its network's current ones, in order.
    #[schema(min_items = 1, max_items = 64)]
    nodes: Vec<NetworkNode>,
}

impl AddManyRequest {
    /// Checks it, reading nothing: 1 to 64 nodes.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        ensure!(
            (1..=64).contains(&self.nodes.len()),
            InvalidArgument,
            field = "nodes",
            "add 1 to 64 nodes at once"
        );
        Ok(())
    }

    /// Each node with its network, in order.
    fn nodes(self) -> Vec<(base::Network, rpc::Endpoint)> {
        let nodes = self.nodes.into_iter().map(|node| {
            let network = base::Network::new(base::Chain::new(node.chain), node.network);
            (network, rpc::Endpoint::new(node.endpoint))
        });
        nodes.collect()
    }
}

/// The networks a change touched.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = NetworkEndpointsChanged)]
struct AddManyResponse {
    /// Networks in chain, then name, order.
    networks: Vec<EndpointsResponse>,
}

#[scope::utoipa(
    post,
    path = "/api/org/networks/endpoints",
    operation_id = "endpoints_create",
    summary = "Add RPC nodes to one or more networks",
    description = "Appends each node after its network's current ones, stores every changed \
        list in one write (all or none), then sends every later call of those networks to \
        their new lists. A provider's nodes for several networks are added at once this way.",
    request_body = AddManyRequest,
    responses(
        (status = 200, description = "Nodes stored and in use", body = AddManyResponse),
        (status = 400, description = "Malformed node, a list above 16 nodes, or a node that \
            fails or serves another chain", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "A network is not configured", body = Error),
        (status = 503, description = "The nodes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn add_many(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    request: Result<Json<AddManyRequest>, JsonRejection>,
) -> Result<Json<AddManyResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.endpoints");
    do_add_many(&state, Some(&org), request).await
}

#[scope::utoipa(
    post,
    path = "/api/networks/endpoints",
    operation_id = "all_endpoints_create",
    summary = "Add server RPC nodes to one or more networks",
    description = "Appends each node to the server's shared RPC list for its network in one \
        write (all or none) and reloads the transports.",
    request_body = AddManyRequest,
    responses(
        (status = 200, description = "Nodes stored and in use", body = AddManyResponse),
        (status = 400, description = "Malformed node, a list above 16 nodes, or a node that \
            fails or serves another chain", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "A network is not configured", body = Error),
        (status = 503, description = "The nodes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn add_many_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    request: Result<Json<AddManyRequest>, JsonRejection>,
) -> Result<Json<AddManyResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.endpoints");
    do_add_many(&state, None, request).await
}

async fn do_add_many(
    state: &AppState,
    owner: Option<&OrgId>,
    request: Result<Json<AddManyRequest>, JsonRejection>,
) -> Result<Json<AddManyResponse>, Error> {
    let Json(request) = request?;
    request.validate()?;
    let nodes = request.nodes();
    let changed = networks::add_endpoints_each(&state.containers, owner, nodes).await?;
    let networks = changed.into_iter().map(Into::into).collect();
    Ok(Json(AddManyResponse { networks }))
}

/// One node of a network.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
struct NodePath {
    chain: String,
    network: String,
    /// The node's `id`, as `endpoints` lists it.
    id: i64,
}

#[scope::utoipa(
    delete,
    path = "/api/org/networks/{chain}/{network}/endpoints/{id}",
    operation_id = "network_endpoint_delete",
    summary = "Remove one RPC node of an organization",
    description = "Removes the organization's own node `id` and its routes. Removing the \
        last one falls back to the server's shared nodes.",
    params(NodePath),
    responses(
        (status = 200, description = "Node removed", body = EndpointsResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such node, or network not configured",
            body = Error),
        (status = 503, description = "The nodes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn remove(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NodePath>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.endpoints");
    do_remove(&state, Some(&org), path).await
}

#[scope::utoipa(
    delete,
    path = "/api/networks/{chain}/{network}/endpoints/{id}",
    operation_id = "all_network_endpoint_delete",
    summary = "Remove one server RPC node of a network",
    description = "Removes the server's node `id` and its routes, stores the rest and uses \
        them from now on. A network's last server node cannot be removed.",
    params(NodePath),
    responses(
        (status = 200, description = "Node removed", body = EndpointsResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such node, or network not configured",
            body = Error),
        (status = 422, description = "It is the network's last node", body = Error),
        (status = 503, description = "The nodes could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn remove_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NodePath>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.endpoints");
    do_remove(&state, None, path).await
}

async fn do_remove(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NodePath,
) -> Result<Json<EndpointsResponse>, Error> {
    let network = base::Network::new(base::Chain::new(path.chain), path.network);
    let nodes = networks::remove_endpoint(&state.containers, owner, &network, path.id);
    Ok(Json(nodes.await?.into()))
}

/// Whether the transport uses a node.
#[derive(Clone, Copy, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[schema(as = RpcNodeState)]
#[serde(rename_all = "snake_case")]
enum NodeState {
    /// Used: calls go to it.
    Enabled,
    /// Left out: no call goes to it, its routes skip it.
    Disabled,
}

/// `PUT /api/org/networks/{chain}/{network}/endpoints/{id}/state` body.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[schema(as = SetRpcNodeState)]
#[serde(deny_unknown_fields)]
struct StateRequest {
    /// `disabled`: no call goes to it, its routes skip it (a `manual`
    /// record); `enabled`: used again, its reason cleared (an `enabled`
    /// record).
    state: NodeState,
    /// Why, kept in its records (`failures`); none: `by hand`.
    reason: Option<String>,
}

#[scope::utoipa(
    put,
    path = "/api/org/networks/{chain}/{network}/endpoints/{id}/state",
    operation_id = "network_endpoint_state_update",
    summary = "Enable or disable one custom RPC node of an organization",
    description = "Stores why (a `manual` record disables, an `enabled` one enables), then \
        sends this organization's later calls to its enabled custom nodes only; a route skips \
        a disabled node. Disabling the organization's last enabled custom node falls back to \
        the server's shared nodes without idling indexing or blocking sends. Asks no node.",
    params(NodePath),
    request_body = StateRequest,
    responses(
        (status = 200, description = "Stored and in use", body = EndpointsResponse),
        (status = 400, description = "Malformed body", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such node, or network not configured",
            body = Error),
        (status = 503, description = "The state could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn set_state(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NodePath>,
    request: Result<Json<StateRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.endpoints");
    do_set_state(&state, Some(&org), path, request).await
}

#[scope::utoipa(
    put,
    path = "/api/networks/{chain}/{network}/endpoints/{id}/state",
    operation_id = "all_network_endpoint_state_update",
    summary = "Enable or disable one server RPC node of a network",
    description = "Stores why (a `manual` record disables, an `enabled` one enables), then \
        reloads the server's transport. Disabling the last enabled server node idles the \
        network's index job until one is enabled again.",
    params(NodePath),
    request_body = StateRequest,
    responses(
        (status = 200, description = "Stored and in use", body = EndpointsResponse),
        (status = 400, description = "Malformed body", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such node, or network not configured",
            body = Error),
        (status = 503, description = "The state could not be stored", body = Error)
    ),
    tag = "networks"
)]
async fn set_state_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NodePath>,
    request: Result<Json<StateRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.endpoints");
    do_set_state(&state, None, path, request).await
}

async fn do_set_state(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NodePath,
    request: Result<Json<StateRequest>, JsonRejection>,
) -> Result<Json<EndpointsResponse>, Error> {
    let Json(request) = request?;
    let network = base::Network::new(base::Chain::new(path.chain), path.network);
    let nodes = networks::set_endpoint_state(
        &state.containers,
        owner,
        &network,
        path.id,
        request.state == NodeState::Enabled,
        request.reason,
    );
    Ok(Json(nodes.await?.into()))
}

/// `GET /api/org/networks/{chain}/{network}/endpoints/{id}/failures`: a page of
/// what disabled or enabled a node.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = RpcNodeFailureList)]
struct FailuresResponse {
    /// The node's records, newest first.
    #[schema(value_type = Vec<EndpointFailure>)]
    failures: EndpointFailures,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/networks/{chain}/{network}/endpoints/{id}/failures",
    operation_id = "network_endpoint_failures_list",
    summary = "List what disabled or enabled one RPC node",
    description = "Every failure of the node it cannot recover from (which disabled it: \
        `http_401`, `http_403`, `http_404`, `wrong_chain`, ...) and every disable or enable by \
        hand (`manual`, `enabled`), newest first, a page at a time: when, the kind and why. The newest is its state. A failure it \
        may recover from (a rate limit, a timeout) is in the logs (`rpc.http`).",
    params(NodePath, IndexParams),
    responses(
        (status = 200, description = "The node's records", body = FailuresResponse),
        (status = 400, description = "Malformed query, cursor, or limit", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such node, or network not configured",
            body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "networks"
)]
async fn list_failures(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NodePath>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<FailuresResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.endpoints:read");
    do_list_failures(&state, Some(&org), path, index).await
}

#[scope::utoipa(
    get,
    path = "/api/networks/{chain}/{network}/endpoints/{id}/failures",
    operation_id = "all_network_endpoint_failures_list",
    summary = "List what disabled or enabled one server RPC node",
    description = "Every unrecoverable failure and manual state change of a server RPC \
        node, newest first.",
    params(NodePath, IndexParams),
    responses(
        (status = 200, description = "The node's records", body = FailuresResponse),
        (status = 400, description = "Malformed query, cursor, or limit", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such node, or network not configured",
            body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "networks"
)]
async fn list_failures_all(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NodePath>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<FailuresResponse>, Error> {
    scope::require!(session, "com.hashinbox.networks.endpoints:read");
    do_list_failures(&state, None, path, index).await
}

async fn do_list_failures(
    state: &AppState,
    owner: Option<&OrgId>,
    path: NodePath,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<FailuresResponse>, Error> {
    let Query(index) = index?;
    let page = index.page("failures")?;
    let limit = page.limit;
    let network = base::Network::new(base::Chain::new(path.chain), path.network);
    // Newest first.
    let failures = dsql::with_conn(&state.db, async |c| {
        let nodes = networks::stored(c, owner, &network).await?;
        ensure!(
            nodes.iter().any(|node| node.id == path.id),
            NotFound,
            "no such node"
        );
        Ok::<EndpointFailures, Error>(endpoint_failure::db::find_page(c, path.id, page).await?)
    })
    .await?;
    Ok(Json(FailuresResponse {
        next_cursor: failures.cursor(limit),
        failures,
    }))
}
