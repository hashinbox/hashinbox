//! A trigger whose wallets are a keyed one and a funded watch-only one:
//! the keyed one should still pay, the watch-only one be passed over.

use axum::http::{Method, StatusCode};
use base::testing::{Caps, TestChain};
use serde_json::json;

use super::{App, at_tip, funded, indexed, reaches, settle, unit, until, watched::watch};

pub(super) const NEEDS: Caps = Caps::NONE;

pub(super) fn prepare<T: TestChain>(_chain: &T) {}

pub(super) async fn case<T: TestChain>(app: &App, chain: &T) {
    let keyed = funded(app, chain).await;
    let watched = watch(app, chain, "0x00000000000000000000000000000000000000bb").await;
    app.api.index(&watched, "native", None).await;
    chain.fund(&watched.address, &unit(chain), "native");
    settle(app, chain).await;
    reaches(app, &watched, "native", "balance_confirmed", &unit(chain)).await;
    let payee = indexed(app, chain).await;
    let network = chain.network().network;
    let trigger = json!({
        "id": "mixed",
        "chain": network.chain.as_str(),
        "network": network.name,
        "selector": {"ids": [format!("{}.native", keyed.id), format!("{}.native", watched.id)]},
        "check": {"compare": {
            "of": {"this": {}},
            "aggregate": "sum",
            "operator": "at_least",
            "value": {"value": "0.9"},
        }},
        "action": {"name": "send", "input": {
            "source": {"this": {}},
            "asset": "native",
            "destination": {"select": {"ids": [format!("{}.native", payee.id)]}},
            "amount": {"value": "0.25"},
        }},
    });
    let body = json!({ "triggers": [trigger] });
    let (status, created) = app
        .api
        .call(Method::POST, "/api/org/triggers", Some(body))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    chain.mine(1);
    at_tip(app, chain).await;
    let last = until("a round to decide", || async {
        let last = app.api.get("/api/org/triggers/mixed").await["last_round"].clone();
        if last["confirmed"].as_u64().is_some() {
            return Ok(last);
        }
        Err(last.to_string())
    })
    .await;
    assert!(last["refused"].is_null(), "{last}");
    assert_eq!(last["jobs"].as_u64(), Some(1), "{last}");
}
