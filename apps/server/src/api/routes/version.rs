//! `GET /api/version`: the server's version, and what setup still misses.

use std::sync::Arc;

use axum::{Json, extract::State};
use serde::Serialize;
use utoipa_axum::routes;

use crate::{
    api::{AppState, Error, group::Router},
    config::VERSION,
    usecase::users,
};

pub(super) fn routes(r: &mut Router) {
    r.routes(routes!(read));
}

/// The server's version.
#[derive(Clone, Debug, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[schema(as = Version)]
struct ReadResponse {
    /// The build's version: its git tag description, or the crate version.
    version: String,
    /// True on a fresh install (no user yet); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    missing_root: Option<bool>,
}

#[utoipa::path(
    get,
    path = "/api/version",
    operation_id = "version_get",
    summary = "Read the server's version",
    description = "Public: the version this server was built as, and `missing_root` while \
        no user exists (`POST /api/org/users` creates the root). \
        A 200 means the server is up and serving.",
    responses(
        (status = 200, description = "The version", body = ReadResponse),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "health"
)]
async fn read(State(state): State<Arc<AppState>>) -> Result<Json<ReadResponse>, Error> {
    let exists = dsql::with_conn(&state.db, async |c| {
        users::root_exists(c, &state.root_exists).await
    })
    .await?;
    Ok(Json(ReadResponse {
        version: VERSION.to_owned(),
        missing_root: (!exists).then_some(true),
    }))
}
