//! `GET /api/org`: the request's organization, and its public settings.

use std::{collections::BTreeMap, sync::Arc};

use axum::{Json, extract::State};
use serde::Serialize;
use serde_json::Value;
use utoipa_axum::routes;

use crate::{
    api::{
        AppState, Error,
        group::{Router, org, session},
    },
    models::{organization::Organization, setting},
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(read));
    });
}

/// The request's organization.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = OrganizationRead)]
struct ReadResponse {
    /// Its id, also its subdomain.
    id: String,
    /// Its name.
    name: String,
    /// Every public setting's value (its default when never written), by
    /// key: `{"instance": "hashinbox"}`.
    settings: BTreeMap<String, Value>,
}

#[utoipa::path(
    get,
    path = "/api/org",
    operation_id = "organization_get",
    summary = "Read the organization",
    description = "Public: the organization the request is in, its name and every public \
        setting's value. A user not in it reads none (404).",
    responses(
        (status = 200, description = "The organization", body = ReadResponse),
        (status = 400, description = "No `X-Org`, or one this server does not take", body = Error),
        (status = 404, description = "No such organization, or the caller is not in it", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn read(
    org: Organization,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ReadResponse>, Error> {
    let settings = dsql::with_conn(&state.db, async |c| setting::public(c, &org.id).await).await?;
    Ok(Json(ReadResponse {
        id: org.id.to_string(),
        name: org.name,
        settings,
    }))
}
