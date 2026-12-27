//! `/api/org/wallets/{id}/indexes/{asset}/legs`: an index's mined legs, latest
//! first, a page at a time (its pending legs are on the index itself).

use dsql::Paged as _;
use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use serde::Serialize;
use utoipa_axum::routes;

use error::Error;

use crate::models::Session;

use super::wallet_indexes::IndexPath;
use crate::api::IndexParams;
use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{
        leg::{self, Movement},
        organization::OrgId,
    },
    usecase::wallets,
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(legs));
    });
}

/// `GET /api/org/wallets/{id}/indexes/{asset}/legs`: a page of mined legs.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = LegPage)]
struct LegsResponse {
    /// Live mined legs, latest first, each with the balance after it
    /// (`total`) and its transaction's txid and state (null for a reward).
    legs: Vec<Movement>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/wallets/{id}/indexes/{asset}/legs",
    operation_id = "wallet_index_legs_list",
    summary = "List an index's mined legs",
    description = "The index's legs in live blocks, latest first, each with the balance right \
        after it. Its pending legs are on the index itself.",
    params(IndexPath, IndexParams),
    responses(
        (status = 200, description = "One page of legs", body = LegsResponse),
        (status = 400, description = "Malformed wallet ID, query, cursor, or limit",
            body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "wallets"
)]
async fn legs(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<IndexPath>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<LegsResponse>, Error> {
    scope::require!(
        session,
        "com.hashinbox.org.wallets[{id}].indexes:read",
        id = path.id
    );
    let Query(index) = index?;
    let page = index.page("legs")?;
    let limit = page.limit;
    let container = state.containers.get(&org).await?;
    let (_, index) = wallets::index_id(&container, &path.wallet()?, &path.asset)?;
    let legs = dsql::with_conn(&state.db, async |c| {
        leg::db::find_page(c, &org, &index, page).await
    })
    .await?;
    Ok(Json(LegsResponse {
        next_cursor: legs.cursor(limit),
        legs,
    }))
}
