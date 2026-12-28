//! `/api/session`: the session is the JWT (design 096). A login with a
//! password or the user's recovery passphrase (with its two-factor code) issues
//! one, in the answer and as the browser's cookie; the caller's is read back
//! decoded; logging out drops the cookie, everywhere refuses every session
//! the user issued until now. A key signs its own, for `/api/org` alone.

use std::sync::Arc;

use axum::{
    Json,
    extract::{
        Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use error::{Error, bail, ensure};

use crate::{
    api::{
        AppState,
        group::{Router, org, session},
    },
    auth,
    models::{
        Session, User,
        organization::{OrgId, Organization},
        session::{Amr, Claimed},
        user,
    },
    usecase::{
        now,
        sessions::{self, Credential, Login, Packed},
    },
};

pub(super) fn routes(r: &mut Router) {
    r.group([org], |r| {
        r.routes(routes!(create));
    });
    r.group([session], |r| {
        r.routes(routes!(read, delete));
    });
}

/// `POST /api/session` body: `email` and `password` or `passphrase` (and
/// the `X-Totp` header) log in.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = CreateSessionRequest)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    /// A login: the user's email.
    #[serde(default)]
    #[schema(nullable = false)]
    email: Option<String>,
    /// A login: the user's password; or `passphrase`, not both.
    #[serde(default)]
    #[schema(nullable = false)]
    password: Option<String>,
    /// A login: the user's recovery passphrase (12 words, any spacing or
    /// case); or `password`, not both.
    #[serde(default)]
    #[schema(nullable = false)]
    passphrase: Option<String>,
    /// Fewer scopes than the user's, everywhere or in any organization,
    /// packed (`{"com.hashinbox": ["org.wallets[x]:read"]}`); the user's, as
    /// they change, when absent.
    #[serde(default)]
    #[schema(nullable = false, value_type = Option<std::collections::BTreeMap<String, scope::Group>>)]
    scopes: Option<Packed>,
    /// Seconds it lasts, 1 or more; 43200 when absent.

    #[serde(default)]
    #[schema(nullable = false, minimum = 1)]
    ttl: Option<i64>,
}

impl CreateRequest {
    /// Checks a `ttl` of 1 second or more, `scopes` this server knows.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        ensure!(
            self.ttl.is_none_or(|ttl| ttl >= 1),
            InvalidArgument,
            field = "ttl",
            "must be 1 second or more"
        );
        if let Some(scopes) = &self.scopes {
            auth::unpacked(scopes)?;
        }
        Ok(())
    }

    /// The login it asks for: an email, and a password or a passphrase,
    /// exactly one; in `org` if it names one; `totp` the two-factor code sent.
    fn login(self, org: Option<OrgId>, totp: Option<String>) -> Result<Login, Error> {
        let credential = match (self.password, self.passphrase) {
            (Some(password), None) => Credential::Password(password),
            (None, Some(passphrase)) => Credential::Passphrase(passphrase),
            _ => bail!(
                InvalidArgument,
                "a login needs a password or a passphrase, exactly one"
            ),
        };
        let Some(email) = self.email else {
            bail!(InvalidArgument, field = "email", "a login needs an email");
        };
        Ok(Login {
            org,
            email,
            credential,
            totp,
            scopes: self.scopes,
            ttl: self.ttl,
        })
    }
}

/// A session issued.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = IssuedSession)]
pub(super) struct CreateResponse {
    /// The JWT: send it as `Authorization: Bearer …`.
    token: String,
    /// Unix seconds it expires.
    expires_at: i64,
    /// The fewer scopes it asked for, packed; absent: all the user's, as they
    /// change.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false, value_type = Option<std::collections::BTreeMap<String, scope::Group>>)]
    scopes: Option<Packed>,
    /// The logged-in user.
    user: User,
}

impl CreateResponse {
    /// The answer for `session` issued as `token`, logged in as `user`,
    /// and the cookie keeping it, in `state`'s mode.
    pub(super) fn new(
        state: &AppState,
        token: String,
        session: Claimed,
        user: User,
    ) -> Result<(httpio::SetCookie, Json<Self>), Error> {
        let ttl = session.expires_at - now().div_euclid(1000);
        let cookie = state.cookie().set(&token, ttl)?;
        let answer = Self {
            token,
            expires_at: session.expires_at,
            scopes: session.scopes.map(|scopes| scopes.pack()),
            user,
        };
        Ok((cookie, Json(answer)))
    }
}

/// The request header carrying a two-factor code.
const X_TOTP: &str = "x-totp";

/// The two-factor code `headers` send (`X-Totp`), if they do.
pub(super) fn totp_of(headers: &HeaderMap) -> Option<String> {
    let code = headers.get(X_TOTP)?.to_str().ok()?.trim();
    (!code.is_empty()).then(|| code.to_owned())
}

#[utoipa::path(
    post,
    path = "/api/session",
    operation_id = "session_create",
    summary = "Log in",
    description = "With `email` and `password` or `passphrase` (the user's 12 \
        recovery words; and the 6-digit code as header `X-Totp` once two-factor is on) and no \
        `Authorization`: a session of the user, in every organization they are in, \
        its scopes or fewer, also set as the cookie `hashinbox_session`; its `amr` `pwd` or \
        `passphrase` (and `otp`). A wrong email, password, passphrase or code (or a code used \
        already), or a user not in the organization `X-Org` names, answers the same 401 `wrong_credentials`; the rest right without `X-Totp` \
        answers 401 `totp_required`. Never a key's session: a key signs its own.",
    request_body = CreateRequest,
    responses(
        (status = 201, description = "Issued", body = CreateResponse),
        (status = 400, description = "Malformed body, scopes or ttl; neither or both of \
            password and passphrase", body = Error),
        (status = 404, description = "No such organization", body = Error),
        (status = 401, description = "Wrong email, password, passphrase or code \
            (`wrong_credentials`), or `totp_required`", body = Error),
        (status = 403, description = "Scopes wider than the user's", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn create(
    org: Option<Organization>,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    request: Result<Json<CreateRequest>, JsonRejection>,
) -> Result<impl IntoResponse, Error> {
    let Json(request) = request?;
    request.validate()?;
    let login = request.login(org.map(|org| org.id), totp_of(&headers))?;
    let (token, session, user) = sessions::login(&state.db, login).await?;
    let (cookie, answer) = CreateResponse::new(&state, token, session, user)?;
    Ok((StatusCode::CREATED, cookie, answer))
}

/// The caller's session, decoded and checked.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = SessionRead)]
struct ReadResponse {
    /// Its user.
    user: User,
    /// What it may do above organizations, packed.
    #[schema(value_type = std::collections::BTreeMap<String, scope::Group>)]
    scopes: Packed,
    /// Unix seconds.
    issued_at: i64,
    /// Unix seconds.
    expires_at: i64,
    /// How its login proved who it is (`pwd` or `passphrase`, then `otp`).
    amr: Vec<Amr>,
}

#[utoipa::path(
    get,
    path = "/api/session",
    operation_id = "session_get",
    summary = "Read the caller's session",
    description = "The user's session the bearer token or cookie is, decoded and checked: \
        its user, scopes above organizations (expanded with `x-hashinbox-depends`), times and \
        `amr`.",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The session", body = ReadResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error)
    ),
    tag = "auth"
)]
async fn read(session: Session) -> Json<ReadResponse> {
    Json(ReadResponse {
        user: session.user,
        scopes: session.scopes.pack(),
        issued_at: session.claims.issued_at,
        expires_at: session.claims.expires_at,
        amr: session.claims.amr,
    })
}

/// `DELETE /api/session` query.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct DeleteQuery {
    /// Every session the user and their keys issued until now: refused.
    #[serde(default)]
    all: bool,
}

#[utoipa::path(
    delete,
    path = "/api/session",
    operation_id = "session_delete",
    summary = "Log out",
    description = "Alone, drops the cookie: another client forgets its token. With \
        `all=true`, every session the user and their keys issued until now answers 401, \
        this one too.",
    params(DeleteQuery),
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Logged out"),
        (status = 400, description = "Malformed query", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn delete(
    session: Session,
    State(state): State<Arc<AppState>>,
    query: Result<Query<DeleteQuery>, QueryRejection>,
) -> Result<impl IntoResponse, Error> {
    let Query(query) = query?;
    if query.all {
        dsql::with_conn(&state.db, async |c| {
            user::db::invalidate(c, &session.user.id, now()).await
        })
        .await?;
    }
    let dropped = state.cookie().clear()?;
    Ok((StatusCode::NO_CONTENT, dropped))
}
