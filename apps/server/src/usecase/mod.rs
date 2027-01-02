//! The server's business over its models, with nothing transport-shaped in
//! it: what any caller (the HTTP API, a worker, another transport) asks.
//! One file per resource (`networks`, `wallets`, `stats`): what earns a
//! layer of its own (shared by several callers, spanning several models,
//! or calling the container, nodes or queue), typed inputs in, models or
//! plain results or an `Error` by kind out; the rest lives in its route. Beside them, the ports:
//! `transport` is a network's nodes and the selection over them (each
//! stored node built with `decorators`: guarded, which turns one that
//! cannot recover off through its `nodes::NodeSwitch`, and counted), `logs` keeps the
//! events (`DbLayer`) and reads them back, `sdk` puts
//! `base`'s store traits on the models, `tasks` is the job queue, `trigger`
//! the trigger package's store, `market` the markets' USD quotes, and
//! `workers` are the background jobs with their executor. `containers` holds
//! each organization's running networks.

pub(crate) mod blocks;
pub(crate) mod bootstrap;
pub(crate) mod containers;
mod decorators;
pub(crate) mod indexes;
pub(crate) mod logs;
pub(crate) mod market;
pub(crate) mod networks;
mod nodes;
pub(crate) mod sdk;
pub(crate) mod sessions;
pub(crate) mod stats;
pub(crate) mod tasks;
mod transport;
pub(crate) mod trigger;
pub(crate) mod users;
pub(crate) mod wallets;
pub(crate) mod workers;

pub(crate) use containers::Containers;
pub(crate) use networks::Chains;
pub(crate) use nodes::Open;
#[cfg(test)]
pub(crate) use nodes::http;
pub(crate) use transport::{NO_ENABLED_ENDPOINT, OrgTransport, Served, Transport};

/// `network` as events name it: `chain/name`.
pub(crate) fn network_label(network: &base::Network) -> String {
    format!("{}/{}", network.chain, network.name)
}

/// The span a server network job runs in: names `network=chain/name` with no
/// organization (`org_id = NULL`).
pub(crate) fn server_network_span(network: &base::Network) -> tracing::Span {
    tracing::info_span!("network", network = %network_label(network))
}

/// The span a network's work runs in: every event inside names it
/// (`network=chain/name`) and whose it is (`org`).
pub(crate) fn network_span(
    org: &crate::models::organization::OrgId,
    network: &base::Network,
) -> tracing::Span {
    tracing::info_span!("network", %org, network = %network_label(network))
}

/// Now, Unix ms.
pub(crate) fn now() -> i64 {
    i64::try_from(::tasks::now()).unwrap_or(i64::MAX)
}
