//! `/api/org/networks/{chain}/{network}/transactions`: a network's kept
//! transactions, pending (the mempool as this server knows it) and mined.
//! Only transactions of indexed addresses are kept.

use dsql::Paged as _;
use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use error::Error;

use crate::models::Session;

use super::networks::NetworkPath;
use crate::api::IndexParams;
use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{
        organization::OrgId,
        transaction::{self, Transaction},
    },
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list));
    });
}

/// Query of `GET /api/org/networks/{chain}/{network}/transactions`.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct ListQuery {
    /// Only pending ones (true), oldest sent first; otherwise (the default)
    /// pending and mined in live blocks, newest first.
    pending: Option<bool>,
}

/// `GET /api/org/networks/{chain}/{network}/transactions`: a page of transactions.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = NetworkTransactions)]
struct ListResponse {
    /// The transactions, with their legs.
    transactions: Vec<Transaction>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/networks/{chain}/{network}/transactions",
    operation_id = "network_transactions_list",
    summary = "List a network's transactions, or only its pending ones",
    params(NetworkPath, ListQuery, IndexParams),
    responses(
        (status = 200, description = "The transactions", body = ListResponse),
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
    query: Result<Query<ListQuery>, QueryRejection>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.transactions:read");
    let Query(query) = query?;
    let Query(index) = index?;
    let page = index.page("transactions")?;
    let limit = page.limit;
    let network = path.network();
    // Not configured here: 404 (`unsupported`), not an empty page.
    state.containers.get(&org).await?.service(&network)?;
    // Only the pending ones, oldest sent first; else pending and mined in
    // live blocks, newest first. One read: the page and whose its legs are
    // agree.
    let transactions = dsql::with_conn(&state.db, async |c| {
        dsql::read(c, async |tx| {
            if query.pending == Some(true) {
                return transaction::db::find_pending_page(tx, &org, &network, page).await;
            }
            transaction::db::find_page(tx, &org, &network, page).await
        })
        .await
    })
    .await?;
    Ok(Json(ListResponse {
        next_cursor: transactions.cursor(limit),
        transactions,
    }))
}
