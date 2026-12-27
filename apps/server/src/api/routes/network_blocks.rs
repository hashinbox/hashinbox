//! `/api/org/networks/{chain}/{network}/blocks`: a network's last kept blocks.

use dsql::Paged as _;
use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use error::{Error, Kind, ResultExt as _};

use crate::models::Session;

use super::networks::NetworkPath;
use crate::api::IndexParams;
use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{Block, block, organization::OrgId},
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list));
        r.routes(routes!(read));
    });
}

/// `GET /api/org/networks/{chain}/{network}/blocks`: a page of blocks.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = BlockList)]
struct ListResponse {
    /// Live kept blocks, latest first.
    blocks: Vec<Block>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/networks/{chain}/{network}/blocks",
    operation_id = "network_blocks_list",
    summary = "List a network's last kept blocks",
    description = "Live kept blocks, latest first, a page at a time.",
    params(NetworkPath, IndexParams),
    responses(
        (status = 200, description = "The last blocks", body = ListResponse),
        (status = 400, description = "Malformed query, cursor, or limit", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "The network is not configured", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "networks"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<NetworkPath>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks:read");
    let Query(index) = index?;
    let page = index.page("blocks")?;
    let limit = page.limit;
    let network = path.network();
    // Not configured here: 404 (`unsupported`), not an empty page.
    state.containers.get(&org).await?.service(&network)?;
    // Live, latest first.
    let blocks = dsql::with_conn(&state.db, async |c| {
        block::db::find_page(c, &org, &network, page).await
    })
    .await?;
    Ok(Json(ListResponse {
        next_cursor: blocks.cursor(limit),
        blocks,
    }))
}

/// One block of a network.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
pub(super) struct BlockPath {
    /// Chain name, as `GET /api/org/networks` lists it.
    chain: String,
    /// Network name, as `GET /api/org/networks` lists it.
    network: String,
    /// Native position (height or slot).
    position: u64,
}

impl BlockPath {
    /// The network, when configured (a 404 when not), and the position.
    pub(super) fn at(&self) -> Result<(base::Network, i64), Error> {
        let network = base::Network::new(base::Chain::new(&self.chain), self.network.clone());
        let position = i64::try_from(self.position)
            .with_kind(Kind::InvalidArgument)
            .field("position", "above the database's integer range")?;

        Ok((network, position))
    }
}

#[scope::utoipa(
    get,
    path = "/api/org/networks/{chain}/{network}/blocks/{position}",
    operation_id = "network_block_get",
    summary = "Read one kept block of a network",
    params(BlockPath),
    responses(
        (status = 200, description = "The block", body = Block),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "The network is not configured, or no live block is kept at this position", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "networks"
)]
async fn read(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<BlockPath>,
) -> Result<Json<Block>, Error> {
    scope::require!(session, "com.hashinbox.org.networks:read");
    let (network, position) = path.at()?;
    let found = dsql::with_conn(&state.db, async |c| {
        block::db::get_by_position(c, &org, &network, position)
            .await
            .optional()
    });
    let found = found.await?;
    Ok(Json(found.ok_or_else(|| {
        Error::not_found("no live block is kept at this position")
    })?))
}
