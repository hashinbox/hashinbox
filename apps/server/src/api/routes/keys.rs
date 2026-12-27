//! `/api/org/keys`: the caller's user's keys in the organization, each
//! working in it alone. Create (scopes covered by the
//! creator's, the secret shown once), list (never a secret), revoke, and
//! rotate (every session the key signed until now refused).

use dsql::Paged as _;
use std::sync::Arc;

use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use error::{Error, ResultExt as _, ensure};

use crate::{
    api::{
        AppState, IndexParams,
        group::{Router, org, session},
    },
    auth, events,
    models::{
        Session, User, UserKey,
        organization::OrgId,
        user,
        user_key::{self, KeySecret},
    },
    usecase::{now, sessions::Packed},
};

pub(super) fn routes(r: &mut Router) {
    r.group([org, session], |r| {
        r.routes(routes!(list, create));
        r.routes(routes!(revoke));
        r.routes(routes!(rotate));
    });
}

/// `GET /api/org/keys`: a page of keys.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = KeyList)]
struct ListResponse {
    /// The caller's user's keys, in id order.
    keys: Vec<UserKey>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/api/org/keys",
    operation_id = "keys_list",
    summary = "List the keys",
    description = "The caller's user's keys, revoked ones too, a page in id order; never a \
        secret.",
    params(IndexParams),
    responses(
        (status = 200, description = "Keys in id order", body = ListResponse),
        (status = 400, description = "Malformed query or limit", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn list(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    index: Result<Query<IndexParams>, QueryRejection>,
) -> Result<Json<ListResponse>, Error> {
    scope::require!(session, "com.hashinbox.org.keys:read");
    let Query(index) = index?;
    let page = index.page("key list")?;
    let limit = page.limit;
    let user = &session.user.id;
    let keys = dsql::with_conn(&state.db, async |c| {
        user_key::db::find_page(c, &org, user, page).await
    })
    .await?;
    Ok(Json(ListResponse {
        next_cursor: keys.cursor(limit),
        keys,
    }))
}

/// `POST /api/org/keys` body.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = CreateKeyRequest)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    /// What it is for, 1 to 128 characters: `shop backend`.
    name: String,
    /// Its scopes, packed, `com.hashinbox.org` or below, covered by the
    /// caller's; the caller's in the organization when absent.
    #[serde(default)]
    #[schema(nullable = false, value_type = Option<std::collections::BTreeMap<String, scope::Group>>)]
    scopes: Option<Packed>,
    /// Unix ms it stops working; never when absent.
    #[serde(default)]
    #[schema(nullable = false)]
    expires_at: Option<i64>,
}

impl CreateRequest {
    /// Checks it, reading nothing: a name (trimmed) of 1 to 128
    /// characters, `scopes` of an organization.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        user::check_name(self.name.trim())?;
        if let Some(scopes) = &self.scopes {
            auth::unpacked_org(scopes)?;
        }
        Ok(())
    }
}

/// A key created, and its secret, shown this once.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = CreatedKey)]
struct CreateResponse {
    /// The key.
    key: UserKey,
    /// `his/…`: its secret, never shown again. Never a bearer token: the
    /// HS256 key, as it is, of the sessions the key signs (`kid` and `iss`:
    /// the key's id).
    secret: String,
}

#[scope::utoipa(
    post,
    path = "/api/org/keys",
    operation_id = "keys_create",
    summary = "Create a key",
    description = "A key of the caller's user, its scopes covered by the caller's. Its secret \
        is in this answer only.",
    request_body = CreateRequest,
    responses(
        (status = 201, description = "Created", body = CreateResponse),
        (status = 400, description = "Malformed body, name or scopes", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope, or scopes wider than the caller's",
            body = Error),
        (status = 422, description = "The caller is not in the organization", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn create(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    request: Result<Json<CreateRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<CreateResponse>), Error> {
    scope::require!(session, "com.hashinbox.org.keys");
    let Json(request) = request?;
    request.validate()?;
    ensure!(
        session.org_user.is_some(),
        FailedPrecondition,
        "a key is its organization's: only a user in it has one"
    );
    let (user, within) = (&session.user, &session.scopes);
    // Its scopes covered by the creator's session's; theirs when absent.
    let scopes = match &request.scopes {
        Some(packed) => auth::narrowed(packed, within)?,
        None => within.common(&auth::organization()),
    };
    let secret = KeySecret::generate()?;
    let key = UserKey::new(
        org,
        user.id.clone(),
        request.name.trim().to_owned(),
        scopes,
        request.expires_at,
        &secret,
        now(),
    )?;
    dsql::with_conn(&state.db, async |c| user_key::db::insert(c, &key).await).await?;
    tracing::info!(target: events::AUTH_KEY_CREATED, key = key.id, user = user.id);
    let secret = secret.reveal().to_owned();
    Ok((StatusCode::CREATED, Json(CreateResponse { key, secret })))
}

/// The key a route changes.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
struct KeyPath {
    /// Its id without `hip/` (or `hip%2F…`).
    id: String,
}

impl KeyPath {
    /// The key's id: `hip/{id}`.
    fn key_id(&self) -> String {
        let id = self.id.strip_prefix("hip/").unwrap_or(&self.id);
        format!("hip/{id}")
    }
}

#[scope::utoipa(
    delete,
    path = "/api/org/keys/{id}",
    operation_id = "key_revoke",
    summary = "Revoke a key",
    description = "Every session the key signed answers 401 for good. `id` \
        is the key's id without `hip/`.",
    params(KeyPath),
    responses(
        (status = 204, description = "Revoked"),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such key of the caller's user, or revoked already",
            body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn revoke(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<KeyPath>,
) -> Result<StatusCode, Error> {
    scope::require!(session, "com.hashinbox.org.keys");
    let id = path.key_id();
    // It and every session it signed refused for good.
    change(&state, &org, &session.user, &id, user_key::db::revoke).await?;
    tracing::info!(target: events::AUTH_KEY_REVOKED, key = id, user = session.user.id);
    Ok(StatusCode::NO_CONTENT)
}

#[scope::utoipa(
    post,
    path = "/api/org/keys/{id}/rotate",
    operation_id = "key_rotate",
    summary = "Rotate a key's sessions",
    description = "Every session the key signed until now answers 401; the key itself keeps \
        working. `id` is the key's id without `hip/`.",
    params(KeyPath),
    responses(
        (status = 200, description = "Rotated", body = UserKey),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such key of the caller's user", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn rotate(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<KeyPath>,
) -> Result<Json<UserKey>, Error> {
    scope::require!(session, "com.hashinbox.org.keys");
    // Every session it signed until now refused; the key keeps working.
    let key = change(
        &state,
        &org,
        &session.user,
        &path.key_id(),
        user_key::db::invalidate,
    )
    .await?;
    Ok(Json(key))
}

/// Runs `change` (revoke or invalidate) on `user`'s key `id` of `org` at now: the
/// key, changed. Not found when `user` has no such key, or it is revoked.
async fn change(
    state: &AppState,
    org: &OrgId,
    user: &User,
    id: &str,
    change: impl AsyncFnOnce(&mut dsql::Conn, &OrgId, &str, &str, i64) -> diesel::QueryResult<usize>,
) -> Result<UserKey, Error> {
    let changed = dsql::with_conn(&state.db, async |c| {
        dsql::begin(c, async |tx| {
            if change(tx, org, &user.id, id, now()).await? == 0 {
                return Ok::<_, Error>(None);
            }
            user_key::db::get(tx, org, id).await.optional()
        })
        .await
    })
    .await?;
    changed.ok_or_else(|| Error::not_found("no such key, or revoked already"))
}
