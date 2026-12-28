//! One module per resource, each adding its own `routes` to the one router
//! here. Authentication is the router's one middleware
//! (`api::middleware`); a handler takes `Session`, or not.

mod assets;
mod health;
mod jobs;
mod keys;
mod logs;
mod markets;
mod network_block_transactions;
mod network_blocks;
mod network_endpoint_routes;
mod network_endpoints;
mod network_transactions;
mod networks;
mod openapi;
mod organization;
mod session;
mod settings;
mod stats;
mod triggers;
mod user;
mod users;
mod version;
mod wallet_index_legs;
mod wallet_indexes;
mod wallet_tags;
mod wallet_transactions;
mod wallets;

use utoipa::OpenApi;

use crate::api::{Contract, group::Router};

/// Every route, each resource adding its own with the middleware it uses
/// (`api::group`).
pub(super) fn all() -> Router {
    let mut router = Router::new(Contract::openapi());
    let resources: [fn(&mut Router); 26] = [
        assets::routes,
        jobs::routes,
        keys::routes,
        logs::routes,
        markets::routes,
        network_block_transactions::routes,
        network_blocks::routes,
        network_endpoint_routes::routes,
        network_endpoints::routes,
        network_transactions::routes,
        networks::routes,
        organization::routes,
        session::routes,
        settings::routes,
        stats::routes,
        triggers::routes,
        user::routes,
        users::routes,
        version::routes,
        wallet_index_legs::routes,
        wallet_indexes::routes,
        wallet_tags::routes,
        wallet_transactions::routes,
        wallets::routes,
        health::routes,
        openapi::routes,
    ];
    for routes in resources {
        routes(&mut router);
    }
    router
}
