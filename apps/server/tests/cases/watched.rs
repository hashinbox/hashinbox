//! A watch-only wallet never sends: its funded index reads like any, but a
//! send from it answers 422 at once and queues no job.

use axum::http::{Method, StatusCode};
use base::testing::{Caps, TestChain};
use serde_json::json;

use super::{App, Wallet, jobs, reaches, settle, unit};

pub(super) const NEEDS: Caps = Caps::NONE;

pub(super) fn prepare<T: TestChain>(_chain: &T) {}

pub(super) async fn case<T: TestChain>(app: &App, chain: &T) {
    let watched = watch(app, chain, "0x00000000000000000000000000000000000000aa").await;
    app.api.index(&watched, "native", None).await;
    chain.fund(&watched.address, &unit(chain), "native");
    settle(app, chain).await;
    reaches(app, &watched, "native", "balance_confirmed", &unit(chain)).await;
    let payee = app.api.wallet(&chain.network()).await;
    let body = json!({"asset": "native", "destination": payee.address, "amount": "0.25"});
    let uri = format!("/api/org/wallets/{}/transactions", watched.id);
    let (status, error) = app.api.call(Method::POST, &uri, Some(body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
    assert!(jobs(app, "kind=broadcast").await.is_empty());
    // Nothing held: what it can spend is what it has.
    reaches(
        app,
        &watched,
        "native",
        "balance_confirmed_spendable",
        &unit(chain),
    )
    .await;
}

/// Watches `address` on the chain's network, without a key.
pub(super) async fn watch<T: TestChain>(app: &App, chain: &T, address: &str) -> Wallet {
    let network = chain.network().network;
    let body = json!({
        "chain": network.chain.as_str(),
        "network": network.name,
        "address": address,
    });
    let (status, created) = app
        .api
        .call(Method::POST, "/api/org/wallets", Some(body))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["keyed"], false, "{created}");
    Wallet {
        id: created["id"].as_str().unwrap_or_default().to_owned(),
        address: created["address"].as_str().unwrap_or_default().to_owned(),
    }
}
