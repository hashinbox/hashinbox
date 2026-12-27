//! `/api/org/settings`: the organization's settings, each declared in code
//! (`models::setting`). List them, write one (checked by its declaration).

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::IntoParams;
use utoipa_axum::routes;

use error::Error;

use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    events,
    models::{
        Session,
        organization::OrgId,
        setting::{self, Setting},
    },
    usecase::now,
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list));
        r.routes(routes!(write));
    });
}

/// `GET /api/org/settings`.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = SettingList)]
struct ListResponse {
    /// Every setting, in declaration order.
    settings: Vec<Setting>,
}

#[scope::utoipa(
    get,
    path = "/api/org/settings",
    operation_id = "settings_list",
    summary = "List the settings",
    description = "Every setting the server declares: its key, value (its default when never \
        written), default, whether it is public, description and type.",
    responses(
        (status = 200, description = "Every setting", body = ListResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "settings"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.settings:read");
    let settings = dsql::with_conn(&state.db, async |c| setting::list(c, &org).await).await?;
    Ok(Json(ListResponse { settings }))
}

/// The setting a route acts on.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
struct SettingPath {
    /// Its key, as `GET /api/org/settings` lists it.
    key: String,
}

/// `PUT /api/org/settings/{key}` body.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = WriteSettingRequest)]
#[serde(deny_unknown_fields)]
struct WriteRequest {
    /// Its new value: JSON of the setting's type; `null`, where the type
    /// takes it, back to its default.
    value: Value,
}

#[scope::utoipa(
    put,
    path = "/api/org/settings/{key}",
    operation_id = "setting_update",
    summary = "Write a setting",
    description = "Stores the setting's value once it parses as the setting's type and passes \
        its check. `null`, where the type takes it, drops it back to its default. \
        Whether it is public is the declaration's, never the request's.",
    params(SettingPath),
    request_body = WriteRequest,
    responses(
        (status = 200, description = "Stored, as listed", body = Setting),
        (status = 400, description = "Malformed body, unknown key, wrong type or refused value",
            body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "settings"
)]
async fn write(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<SettingPath>,
    request: Result<Json<WriteRequest>, JsonRejection>,
) -> Result<Json<Setting>, Error> {
    scope::require!(session, "com.hashinbox.org.settings");
    let Json(request) = request?;
    let written = setting::writable(&path.key, request.value)?;
    written.validate()?;
    dsql::with_conn(&state.db, async |c| {
        setting::write(c, &org, &written, now()).await
    })
    .await?;
    // Logged with the value only when the setting is public.
    if written.public {
        tracing::info!(target: events::SETTING_CHANGED, key = written.key, value = %written.value);
    } else {
        tracing::info!(target: events::SETTING_CHANGED, key = written.key);
    }
    Ok(Json(written))
}
