//! `/api/org/wallets/tags` and `/api/org/wallets/{id}/tags/{tag}`: the labels on
//! wallets (kept on the wallet row) that trigger selectors pick by
//! (`{"tag": "…"}`).

use dsql::Paged as _;
use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use error::{Error, ensure};

use crate::models::Session;

use crate::api::IndexParams;
use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    models::{
        organization::OrgId,
        wallet::{self, WalletId},
    },
    usecase::wallets,
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list));
        r.routes(routes!(add, remove));
    });
}

/// `GET /api/org/wallets/tags`: a page of tags.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = TagList)]
struct ListResponse {
    /// Tags in use on any wallet, sorted, each once. A wallet's own tags are
    /// on it (`GET /api/org/wallets`).
    tags: Vec<String>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/wallets/tags",
    operation_id = "tags_list",
    summary = "List the tags in use",
    params(IndexParams),
    responses(
        (status = 200, description = "Tags in order", body = ListResponse),
        (status = 400, description = "Malformed query or limit", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "triggers"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.wallets.tags:read");
    let Query(index) = index?;
    let page = index.page("tags")?;
    let limit = page.limit;
    let tags = dsql::with_conn(&state.db, async |c| {
        wallet::db::find_tags_page(c, &org, page).await
    })
    .await?;
    Ok(Json(ListResponse {
        next_cursor: tags.cursor(limit),
        tags,
    }))
}

/// The tag a route acts on.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
struct TagPath {
    /// `{chain}.{network}.{address}`.
    id: String,
    /// 1 to 64 of `[a-z0-9-]`.
    tag: String,
}

impl TagPath {
    /// Checks it, reading nothing: a tag of 1 to 64 of `[a-z0-9-]`.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        let tag = &self.tag;
        ensure!(
            wallet::is_tag(tag),
            InvalidArgument,
            field = "tag",
            "a tag is 1 to 64 of [a-z0-9-]: {tag:?}"
        );
        Ok(())
    }
}

#[scope::utoipa(
    put,
    path = "/api/org/wallets/{id}/tags/{tag}",
    operation_id = "wallet_tag_add",
    summary = "Tag a wallet",
    description = "Tags the wallet, keyed or watch-only; tagging twice keeps one tag.",
    params(TagPath),
    responses(
        (status = 204, description = "Tagged"),
        (status = 400, description = "Malformed wallet ID or tag", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "Wallet is unknown, or network not configured",
            body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "triggers"
)]
async fn add(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<TagPath>,
) -> Result<StatusCode, Error> {
    scope::require!(
        session,
        "com.hashinbox.org.wallets[{id}].tags",
        id = path.id
    );
    path.validate()?;
    let id = WalletId::parse(&path.id)?;
    let container = state.containers.get(&org).await?;
    dsql::with_conn(&state.db, async |c| {
        wallets::set_tag(&container, c, &org, &id, path.tag, true).await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[scope::utoipa(
    delete,
    path = "/api/org/wallets/{id}/tags/{tag}",
    operation_id = "wallet_tag_remove",
    summary = "Untag a wallet",
    description = "Removes the tag from the wallet.",
    params(TagPath),
    responses(
        (status = 204, description = "Untagged"),
        (status = 400, description = "Malformed wallet ID or tag", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such wallet or tag, or network not configured",
            body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "triggers"
)]
async fn remove(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<TagPath>,
) -> Result<StatusCode, Error> {
    scope::require!(
        session,
        "com.hashinbox.org.wallets[{id}].tags",
        id = path.id
    );
    path.validate()?;
    let id = WalletId::parse(&path.id)?;
    let container = state.containers.get(&org).await?;
    dsql::with_conn(&state.db, async |c| {
        wallets::set_tag(&container, c, &org, &id, path.tag, false).await
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
