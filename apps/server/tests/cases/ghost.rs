//! One kept wallet of a network that is not built (its settings no longer
//! parse, its chain left out of a build, a row of a removed network): a
//! send from a wallet of a built network still goes.

use base::testing::{Caps, TestChain};

use super::{App, accepted, funded};

pub(super) const NEEDS: Caps = Caps::NONE;

pub(super) fn prepare<T: TestChain>(_chain: &T) {}

pub(super) async fn case<T: TestChain>(app: &App, chain: &T) {
    let wallet = funded(app, chain).await;
    let other = app.api.wallet(&chain.network()).await;
    app.sql(
        "INSERT INTO wallet (id, org_id, chain, network, address, curve, secret, tags) \
         SELECT chain || '.ghost.' || address, org_id, chain, 'ghost', address, curve, secret, tags \
         FROM wallet WHERE secret IS NOT NULL LIMIT 1;",
    )
    .await;
    let job = app
        .api
        .send(&wallet, "native", &other.address, "0.25")
        .await;
    accepted(app, &job).await;
}
