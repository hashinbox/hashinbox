//! `/api/user`: the logged-in user (always the caller, like `/api/session`)
//! and the organizations they are in, their password (`PUT`), their recovery
//! passphrase and their two-factor (TOTP). A key works in its organization
//! alone, so none gets here.

use std::sync::Arc;

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use utoipa_axum::routes;

use crypto::{random, totp};
use error::{Error, ResultExt as _, bail, ensure};

use super::session::{CreateResponse as IssuedSession, totp_of};
use crate::{
    api::{
        AppState,
        group::{Router, session},
    },
    events,
    models::{
        Session, User, User2fa,
        organization_user::{self, UserOrganization},
        session::Amr,
        user, user_2fa,
    },
    usecase::{
        now,
        sessions::{self, Credential, TOTP_REQUIRED, reason},
        users::{self, Change},
    },
};

/// The issuer an authenticator app shows for a user's two-factor.
const TOTP_ISSUER: &str = "hashinbox";

pub(super) fn routes(r: &mut Router) {
    r.group([session], |r| {
        r.routes(routes!(read, update));
        r.routes(routes!(start_two_factor, stop_two_factor));
        r.routes(routes!(confirm_two_factor));
        r.routes(routes!(write_recovery, delete_recovery));
    });
}

/// A user's two-factor.
#[derive(Serialize, utoipa::ToSchema)]
struct TwoFactor {
    /// Unix ms it was started.
    created_at: i64,
    /// Unix ms its first code was entered; always present, null: pending,
    /// not on yet.
    #[schema(required)]
    confirmed_at: Option<i64>,
}

/// `GET /api/user`.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = UserRead)]
struct ReadResponse {
    /// The caller's user.
    user: User,
    /// The organizations it is in, by id, and what it may do in each besides
    /// its own scopes.
    organizations: Vec<UserOrganization>,
    /// Its two-factor; always present, null: off.
    #[schema(required)]
    two_factor: Option<TwoFactor>,
}

#[utoipa::path(
    get,
    path = "/api/user",
    operation_id = "own_user_get",
    summary = "Read the logged-in user",
    description = "The caller's user, the scopes it holds everywhere, the organizations it \
        is in and its two-factor.",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The user", body = ReadResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn read(
    session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ReadResponse>, Error> {
    let id = &session.user.id;
    let (organizations, two_factor) = dsql::with_conn(&state.db, async |c| {
        let organizations = organization_user::db::find_by_user(c, id).await?;
        Ok::<_, Error>((organizations, user_2fa::db::get(c, id).await.optional()?))
    })
    .await?;
    Ok(Json(ReadResponse {
        user: session.user,
        organizations,
        two_factor: two_factor.map(|row| TwoFactor {
            created_at: row.created_at,
            confirmed_at: row.confirmed_at,
        }),
    }))
}

/// `PUT /api/user` body: what changes.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = UpdateOwnUserRequest)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    /// The new password, 8 characters at least.
    #[schema(min_length = 8)]
    password: String,
    /// The current password; only a session opened with the recovery
    /// passphrase may leave it out.
    #[serde(default)]
    #[schema(nullable = false)]
    current_password: Option<String>,
}

impl UpdateRequest {
    /// Checks the password as at signup ([`user::check_password`]).
    pub(crate) fn validate(&self) -> Result<(), Error> {
        user::check_password(&self.password)
    }
}

#[utoipa::path(
    put,
    path = "/api/user",
    operation_id = "own_user_update",
    summary = "Change the logged-in user's password",
    description = "Sets a new password, checked as at signup. Asks for the current password, \
        so a stolen session cannot set a new one. The exception is a session opened with the \
        recovery passphrase (its `amr` has `passphrase`): it may leave the current password \
        out, because the words are for a forgotten password, so a stolen session of that kind \
        still can. Every other session the user and their keys issued ends (401); the answer \
        is a fresh session, the caller's scopes and `amr`, the cookie too.",
    request_body = UpdateRequest,
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Changed: a fresh session", body = IssuedSession),
        (status = 400, description = "Malformed body, a password too short, or the current \
            password missing", body = Error),
        (status = 401, description = "Missing or invalid bearer token; the current password \
            wrong (`wrong_credentials`)", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn update(
    session: Session,
    State(state): State<Arc<AppState>>,
    request: Result<Json<UpdateRequest>, JsonRejection>,
) -> Result<impl IntoResponse, Error> {
    let Json(request) = request?;
    request.validate()?;
    match request.current_password {
        Some(current) => ensure!(
            sessions::proves(Some(&session.user), Credential::Password(current)).await?,
            Unauthenticated,
            reason = reason::WRONG_CREDENTIALS,
            "the current password is wrong"
        ),
        None => ensure!(
            session.claims.amr.contains(&Amr::Passphrase),
            InvalidArgument,
            field = "current_password",
            "a new password needs the current password"
        ),
    }
    let hash = users::hashed(request.password).await?;
    let at = users::save(&state.db, &session, Change::Password(&hash)).await?;
    issued(&state, session, at)
}

/// The answer once `session`'s user ended every session of theirs at `at`
/// (Unix ms): a fresh one, of the same id, scopes and `amr`.
fn issued(state: &AppState, session: Session, at: i64) -> Result<impl IntoResponse + use<>, Error> {
    let Session { claims, user, .. } = session;
    let (ttl, next_second) = (sessions::DEFAULT_TTL, at.div_euclid(1000) + 1);
    let (token, issued) = sessions::issue(
        &user,
        claims.id,
        claims.scopes,
        ttl,
        claims.amr,
        next_second,
    );
    IssuedSession::new(state, token, issued, user)
}

/// Who asks to change the recovery passphrase, proved again: the current
/// password or the current words, exactly one.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = RecoveryProof)]
#[serde(deny_unknown_fields)]
struct Proof {
    /// The current password; or `current_passphrase`, not both.
    #[serde(default)]
    #[schema(nullable = false)]
    current_password: Option<String>,
    /// The current 12 words; or `current_password`, not both.
    #[serde(default)]
    #[schema(nullable = false)]
    current_passphrase: Option<String>,
}

impl Proof {
    /// Checks it is `user`'s ([`sessions::proves`]).
    async fn check(self, user: &User) -> Result<(), Error> {
        let credential = match (self.current_password, self.current_passphrase) {
            (Some(password), None) => Credential::Password(password),
            (None, Some(words)) => Credential::Passphrase(words),
            _ => bail!(
                InvalidArgument,
                "needs current_password or current_passphrase, exactly one"
            ),
        };
        ensure!(
            sessions::proves(Some(user), credential).await?,
            Unauthenticated,
            reason = reason::WRONG_CREDENTIALS,
            "the current password or passphrase is wrong"
        );
        Ok(())
    }
}

/// `PUT /api/user/recovery` body.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = WriteRecoveryRequest)]
#[serde(deny_unknown_fields)]
struct WriteRecoveryRequest {
    /// The new words: 12 BIP39 words, any case and spacing.
    passphrase: String,
    /// The current password; or `current_passphrase`, not both.
    #[serde(default)]
    #[schema(nullable = false)]
    current_password: Option<String>,
    /// The current 12 words; or `current_password`, not both.
    #[serde(default)]
    #[schema(nullable = false)]
    current_passphrase: Option<String>,
}

impl WriteRecoveryRequest {
    /// Checks the new words ([`users::check_words`]).
    fn validate(&self) -> Result<(), Error> {
        users::check_words("passphrase", &self.passphrase)
    }
}

#[utoipa::path(
    put,
    path = "/api/user/recovery",
    operation_id = "recovery_update",
    summary = "Set or replace the logged-in user's recovery passphrase",
    description = "12 BIP39 words that log the user in, with their email, in place of the \
        password (two-factor still asked); only their hash is kept. Asks for the current \
        password or the current words: a stolen session cannot leave itself a way back. Every \
        other session the user and their keys issued ends (401); the answer is a fresh one, \
        the cookie too.",
    request_body = WriteRecoveryRequest,
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Set: a fresh session", body = IssuedSession),
        (status = 400, description = "Malformed body, not 12 BIP39 words, or neither or both \
            of the current password and words", body = Error),
        (status = 401, description = "Missing or invalid bearer token; the current password or \
            words wrong (`wrong_credentials`)", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn write_recovery(
    session: Session,
    State(state): State<Arc<AppState>>,
    request: Result<Json<WriteRecoveryRequest>, JsonRejection>,
) -> Result<impl IntoResponse, Error> {
    let Json(request) = request?;
    request.validate()?;
    let proof = Proof {
        current_password: request.current_password,
        current_passphrase: request.current_passphrase,
    };
    proof.check(&session.user).await?;
    let hash = users::hashed_words(&request.passphrase).await?;
    let at = users::save(&state.db, &session, Change::Recovery(Some(&hash))).await?;
    issued(&state, session, at)
}

#[utoipa::path(
    delete,
    path = "/api/user/recovery",
    operation_id = "recovery_delete",
    summary = "Remove the logged-in user's recovery passphrase",
    description = "The words log in no more; sessions stay. Asks for the current password or \
        the current words.",
    request_body = Proof,
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Removed, or there was none"),
        (status = 400, description = "Malformed body, or neither or both of the current \
            password and words", body = Error),
        (status = 401, description = "Missing or invalid bearer token; the current password or \
            words wrong (`wrong_credentials`)", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn delete_recovery(
    session: Session,
    State(state): State<Arc<AppState>>,
    proof: Result<Json<Proof>, JsonRejection>,
) -> Result<StatusCode, Error> {
    let Json(proof) = proof?;
    proof.check(&session.user).await?;
    users::save(&state.db, &session, Change::Recovery(None)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/user/2fa`.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = TwoFactorStarted)]
struct StartResponse {
    /// The `otpauth://` URI for an authenticator app (its QR code).
    uri: String,
}

#[utoipa::path(
    post,
    path = "/api/user/2fa",
    operation_id = "two_factor_start",
    summary = "Start two-factor",
    description = "A new TOTP secret, pending until its first code is confirmed \
        (`POST /api/user/2fa/confirm`); starting again replaces a pending one.",
    security(("bearer" = [])),
    responses(
        (status = 201, description = "Started", body = StartResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 422, description = "Two-factor is on already", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn start_two_factor(
    session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<(StatusCode, Json<StartResponse>), Error> {
    let user = &session.user;
    // A new secret, not on until its first code is confirmed.
    let row = User2fa {
        user_id: user.id.clone(),
        secret: random::<20>()?.to_vec(),
        confirmed_at: None,
        last_step: None,
        created_at: now(),
    };
    let uri = totp::uri(&row.secret, TOTP_ISSUER, &user.email);
    let kept = dsql::with_conn(&state.db, async |c| user_2fa::db::upsert(c, &row).await).await?;
    ensure!(
        kept > 0,
        FailedPrecondition,
        "two-factor is on: turn it off first"
    );
    Ok((StatusCode::CREATED, Json(StartResponse { uri })))
}

#[utoipa::path(
    post,
    path = "/api/user/2fa/confirm",
    operation_id = "two_factor_confirm",
    summary = "Confirm two-factor",
    description = "Its first valid code, the 6 digits the authenticator app shows as header \
        `X-Totp`, turns two-factor on: a login needs a code from now. No `X-Totp` answers 401 \
        `totp_required`; a wrong code, or one used already, 401 `wrong_credentials`.",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "On"),
        (status = 401, description = "Missing or invalid bearer token; no code \
            (`totp_required`); a wrong code (`wrong_credentials`)", body = Error),
        (status = 404, description = "Two-factor was not started", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn confirm_two_factor(
    session: Session,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<StatusCode, Error> {
    let user = &session.user;
    let Some(code) = totp_of(&headers) else {
        bail!(
            Unauthenticated,
            reason = reason::TOTP_REQUIRED,
            "{TOTP_REQUIRED}"
        );
    };
    let row = dsql::with_conn(&state.db, async |c| users::use_code(c, user, code).await).await?;
    if row.confirmed_at.is_none() {
        tracing::info!(target: events::AUTH_2FA_ON, user = user.id);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    delete,
    path = "/api/user/2fa",
    operation_id = "two_factor_stop",
    summary = "Turn two-factor off",
    description = "Needs a valid code as header `X-Totp`; logs the user out everywhere. No \
        `X-Totp` answers 401 `totp_required`; a wrong code, or one used already, 401 \
        `wrong_credentials`.",
    security(("bearer" = [])),
    responses(
        (status = 204, description = "Off"),
        (status = 401, description = "Missing or invalid bearer token; no code \
            (`totp_required`); a wrong code (`wrong_credentials`)", body = Error),
        (status = 404, description = "Two-factor was not started", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn stop_two_factor(
    session: Session,
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<StatusCode, Error> {
    let user = &session.user;
    let Some(code) = totp_of(&headers) else {
        bail!(
            Unauthenticated,
            reason = reason::TOTP_REQUIRED,
            "{TOTP_REQUIRED}"
        );
    };
    // Logs the user out everywhere; the code used and two-factor off in
    // one transaction.
    let id = &user.id;
    dsql::with_conn(&state.db, async |c| {
        dsql::begin(c, async |tx| {
            users::use_code(tx, user, code).await?;
            user_2fa::db::delete(tx, id).await?;
            user::db::invalidate(tx, id, now()).await?;
            Ok::<_, Error>(())
        })
        .await
    })
    .await?;
    tracing::info!(target: events::AUTH_2FA_OFF, user = user.id);
    Ok(StatusCode::NO_CONTENT)
}
