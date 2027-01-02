//! `GET /api/org/assets`: every configured asset.

use std::sync::Arc;

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};
use utoipa_axum::routes;

use crate::models::Session;

use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{Asset, NetworkName, organization::OrgId},
};
use error::Error;

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list));
    });
}

/// One configured asset: its id, where its wallets live, and what they hold.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, utoipa::ToSchema)]
struct Listing {
    /// The id every wallet route's `asset` takes within `network`: `native`,
    /// or a token's chain-owned id.
    asset: String,
    /// The chain and network this asset's wallets live on.
    network: NetworkName,
    /// The held asset's metadata.
    metadata: Asset,
}

/// `GET /api/org/assets`: every configured asset.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[schema(as = AssetList)]
struct ListResponse {
    /// Assets in network, then id, order.
    assets: Vec<Listing>,
}

#[utoipa::path(
    get,
    path = "/api/org/assets",
    operation_id = "assets_list",
    summary = "List every configured asset",
    description = "Every asset of every configured network, with its metadata. This is the \
        only list of assets the wallet routes accept. Any session may read it: every wallet page \
        shows its tickers, decimals and icons.",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Configured assets", body = ListResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error)
    ),
    tag = "assets"
)]
async fn list(
    _org: OrgId,
    _session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ListResponse>, Error> {
    let assets = state.containers.server().await?.assets().into_iter();
    Ok(Json(ListResponse {
        assets: assets.map(Listing::from).collect(),
    }))
}

impl From<base::AssetInfo> for Listing {
    fn from(info: base::AssetInfo) -> Self {
        Self {
            asset: info.asset.id.clone(),
            network: info.asset.network.clone().into(),
            metadata: Asset::from(&info),
        }
    }
}
