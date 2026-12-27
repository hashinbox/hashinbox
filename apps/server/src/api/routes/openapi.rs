use std::sync::Arc;

use axum::{Extension, Json};
use utoipa::openapi::OpenApi;
use utoipa_axum::routes;

use error::{Context as _, Error, Kind, Wrap as _};

use crate::api::group::Router;

pub(super) fn routes(r: &mut Router) {
    r.routes(routes!(read));
}

#[utoipa::path(
    get,
    path = "/openapi.json",
    operation_id = "openapi_get",
    summary = "Read this OpenAPI 3 document",
    description = "The contract every route is generated from; public, like the health routes.",
    responses(
        (status = 200, description = "OpenAPI 3 contract", body = Object),
        (status = 500, description = "The contract could not be encoded", body = Error)
    ),
    tag = "openapi"
)]
async fn read(
    Extension(contract): Extension<Arc<OpenApi>>,
) -> Result<Json<serde_json::Value>, Error> {
    serde_json::to_value(contract.as_ref())
        .map(Json)
        .wrap(Kind::Internal)
        .context("OpenAPI contract could not be encoded")
}
