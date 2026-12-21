//! `/v1/users`: the organization's users. List, create (the root user on a
//! fresh install, needing no `Authorization`, in the default organization
//! only; else scopes covered by the creator's), change scopes, disable.

use dsql::Paged as _;
use std::sync::{Arc, atomic::Ordering};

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
use utoipa_axum::{router::OpenApiRouter, routes};

use error::{Error, ResultExt as _, bail, ensure};

use crate::{
    api::{AppState, IndexParams},
    auth, events,
    models::{
        Session, User,
        organization::OrgId,
        session::{Amr, SessionId},
        user,
    },
    usecase::{
        now,
        sessions::{self, BEARER_REQUIRED, Packed},
        users::{self, NewUser},
    },
};

pub(super) fn routes() -> OpenApiRouter<Arc<AppState>> {
    OpenApiRouter::new()
        .routes(routes!(list, create))
        .routes(routes!(update))
}

/// `GET /v1/users`: a page of users.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = UserList)]
struct ListResponse {
    /// Users in id (creation) order.
    users: Vec<User>,
    /// Pass as `cursor` for the next page; null on the last page. Always
    /// present.
    #[schema(required)]
    next_cursor: Option<String>,
}

#[scope::utoipa(
    get,
    path = "/v1/users",
    operation_id = "users_list",
    summary = "List the users",
    description = "Every user, a page in id order; never a password or a secret.",
    params(IndexParams),
    responses(
        (status = 200, description = "Users in id order", body = ListResponse),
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
    scope::require!(session, "com.hashinbox.users:read");
    let Query(index) = index?;
    let page = index.page("user list")?;
    let limit = page.limit;
    let users = dsql::with_conn(&state.db, async |c| {
        user::db::find_page(c, &org, page).await
    })
    .await?;
    Ok(Json(ListResponse {
        next_cursor: users.cursor(limit),
        users,
    }))
}

/// `POST /v1/users` body.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = CreateUserRequest)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    /// Its login, unique.
    email: String,
    /// Its name, 1 to 128 characters.
    name: String,
    /// Its password, 8 characters at least; absent: no dashboard login
    /// (the root user needs one).
    #[serde(default)]
    #[schema(nullable = false, min_length = 8)]
    password: Option<String>,
    /// Its scopes, packed, covered by the creator's; none when absent.
    /// The root user holds every scope.
    #[serde(default)]
    #[schema(nullable = false, value_type = Option<std::collections::BTreeMap<String, scope::Group>>)]
    scopes: Option<Packed>,
}

impl CreateRequest {
    /// The user asked for, unchecked ([`NewUser::validate`]).
    fn user(self) -> NewUser {
        NewUser::new(&self.email, &self.name, self.password, self.scopes)
    }
}

/// A user created; the root user logged in at once.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = CreatedUser)]
struct CreateResponse {
    /// The user.
    user: User,
    /// The root user's session (a fresh install only): send it as
    /// `Authorization: Bearer …`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    token: Option<String>,
    /// Unix seconds that session expires.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    expires_at: Option<i64>,
}

#[scope::utoipa(
    post,
    path = "/v1/users",
    operation_id = "users_create",
    summary = "Create a user, or the root user on a fresh install",
    description = "With no user yet (`GET /v1/version` says `missing_root`), needs no \
        `Authorization`: creates the root user, holding every scope, logged in at once (its \
        session in the answer); of two racing, one is root and the other answers 409. Else \
        needs `users`, and the new user's scopes must be covered by the caller's.",
    request_body = CreateRequest,
    responses(
        (status = 201, description = "Created", body = CreateResponse),
        (status = 400, description = "Malformed body, email, name, password or scopes",
            body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope, or scopes wider than the caller's",
            body = Error),
        (status = 409, description = "The email is taken, or the root user exists",
            body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn create(
    org: OrgId,
    session: Option<Session>,
    State(state): State<Arc<AppState>>,
    request: Result<Json<CreateRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<CreateResponse>), Error> {
    let Some(session) = session else {
        // Only the default organization is set up through this open call:
        // another one gets its first user from whoever creates it.
        ensure!(org.is_default(), Unauthenticated, "{BEARER_REQUIRED}");
        if state.root_exists.load(Ordering::Relaxed)
            || dsql::with_conn(&state.db, async |c| {
                users::root_exists(c, &state.root_exists).await
            })
            .await?
        {
            bail!(Unauthenticated, "{BEARER_REQUIRED}");
        }
        let Json(request) = request?;
        let new = request.user();
        new.validate()?;
        ensure!(
            new.password.is_some(),
            InvalidArgument,
            field = "password",
            "the root user needs a password"
        );
        // Hashed before the connection is taken.
        let user = users::root_of(new, org).await?;
        // The check that no user exists and the insert are one write, so of
        // two racing only one is root; `root_exists` is set once it commits.
        dsql::with_conn(&state.db, async |c| {
            dsql::begin(c, async |tx| users::insert(tx, &user, true).await).await
        })
        .await?;
        state.root_exists.store(true, Ordering::Relaxed);
        tracing::info!(target: events::AUTH_USER_CREATED, user = user.id, email = user.email, by = "bootstrap");
        // Logged in at once.
        let (scopes, at) = (user.scopes.clone(), now().div_euclid(1000));
        let ttl = sessions::DEFAULT_TTL;
        let id = SessionId::new()?;
        let (token, session) = sessions::issue(&user, id, scopes, ttl, vec![Amr::Pwd], at);
        let created = CreateResponse {
            user,
            token: Some(token),
            expires_at: Some(session.expires_at),
        };
        return Ok((StatusCode::CREATED, Json(created)));
    };
    scope::require!(session, "com.hashinbox.users");
    let Json(request) = request?;
    let new = request.user();
    new.validate()?;
    // Its scopes covered by the creator's session's; none when absent.
    let scopes = match &new.scopes {
        Some(packed) => auth::narrowed(packed, &session.claims.scopes)?,
        None => scope::Scopes::new(),
    };
    let user = users::user_of(new, scopes, org).await?;
    dsql::with_conn(&state.db, async |c| {
        dsql::begin(c, async |tx| users::insert(tx, &user, false).await).await
    })
    .await?;
    tracing::info!(target: events::AUTH_USER_CREATED, user = user.id, email = user.email, by = session.user.id);
    let created = CreateResponse {
        user,
        token: None,
        expires_at: None,
    };
    Ok((StatusCode::CREATED, Json(created)))
}

/// The user a route changes.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
struct UserPath {
    /// Its id.
    id: String,
}

/// `PATCH /v1/users/{id}` body: what changes.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = UpdateUserRequest)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    /// Its new scopes, packed, covered by the caller's.
    #[serde(default)]
    #[schema(nullable = false, value_type = Option<std::collections::BTreeMap<String, scope::Group>>)]
    scopes: Option<Packed>,
    /// Disabled (it, its keys and every session refused), or enabled again.
    #[serde(default)]
    #[schema(nullable = false)]
    disabled: Option<bool>,
}

impl UpdateRequest {
    /// Checks it, reading nothing: `scopes` this server knows.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if let Some(scopes) = &self.scopes {
            auth::unpacked(scopes)?;
        }
        Ok(())
    }
}

#[scope::utoipa(
    patch,
    path = "/v1/users/{id}",
    operation_id = "user_update",
    summary = "Change a user's scopes, or disable it",
    description = "Narrowing a user narrows its keys and sessions at once: one wider than its \
        user answers 401 from the next request on.",
    params(UserPath),
    request_body = UpdateRequest,
    responses(
        (status = 200, description = "Changed", body = User),
        (status = 400, description = "Malformed body or scopes", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope, or scopes wider than the caller's",
            body = Error),
        (status = 404, description = "No such user", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn update(
    org: OrgId,
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<UserPath>,
    request: Result<Json<UpdateRequest>, JsonRejection>,
) -> Result<Json<User>, Error> {
    scope::require!(session, "com.hashinbox.users");
    let Json(request) = request?;
    request.validate()?;
    let id = path.id.as_str();
    // Its new scopes covered by the caller's session's.
    let scopes = request
        .scopes
        .as_ref()
        .map(|packed| auth::narrowed(packed, &session.claims.scopes))
        .transpose()?;
    let disabled_at = request.disabled.map(|disabled| disabled.then(now));
    let changed = dsql::with_conn(&state.db, async |c| {
        dsql::begin(c, async |tx| {
            if let Some(scopes) = &scopes {
                user::db::update_scopes(tx, &org, id, scopes).await?;
            }
            if let Some(at) = disabled_at {
                user::db::update_disabled_at(tx, &org, id, at).await?;
            }
            user::db::get(tx, &org, id).await.optional()
        })
        .await
    })
    .await?;
    Ok(Json(
        changed.ok_or_else(|| Error::not_found("no such user"))?,
    ))
}
