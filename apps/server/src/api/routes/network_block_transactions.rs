//! `/api/org/networks/{chain}/{network}/blocks/{position}/transactions`: a live
//! block's kept transactions, in block order. Only transactions of indexed
//! addresses are kept.

use dsql::Paged as _;
use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use serde::Serialize;
use utoipa_axum::routes;

use diesel::OptionalExtension as _;
use error::Error;

use crate::models::Session;

use super::network_blocks::BlockPath;
use crate::api::IndexParams;
use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{
        block,
        organization::OrgId,
        transaction::{self, Transaction},
    },
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list));
    });
}

/// `GET /api/org/networks/{chain}/{network}/blocks/{position}/transactions`: a
/// page of a block's transactions.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = BlockTransactions)]
struct ListResponse {
    /// The transactions, with their legs, in block order.
    transactions: Vec<Transaction>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/networks/{chain}/{network}/blocks/{position}/transactions",
    operation_id = "network_block_transactions_list",
    summary = "List a live block's kept transactions",
    params(BlockPath, IndexParams),
    responses(
        (status = 200, description = "The transactions", body = ListResponse),
        (status = 400, description = "Malformed query, cursor, or limit", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "The network is not configured, or no live block is kept at this position", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "networks"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<BlockPath>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.networks.transactions:read");
    let Query(index) = index?;
    let (network, position) = path.at()?;
    let page = index.page("transactions")?;
    let limit = page.limit;
    // In block order.
    let transactions = dsql::with_conn(&state.db, async |c| {
        dsql::read(c, async |tx| {
            let Some(block) = block::db::get_by_position(tx, &org, &network, position)
                .await
                .optional()?
            else {
                return diesel::QueryResult::Ok(None);
            };
            let page = transaction::db::find_by_block_page(tx, &org, &block.id, page).await?;
            Ok(Some(page))
        })
        .await
    })
    .await?;
    let transactions =
        transactions.ok_or_else(|| Error::not_found("no live block is kept at this position"))?;
    Ok(Json(ListResponse {
        next_cursor: transactions.cursor(limit),
        transactions,
    }))
}
