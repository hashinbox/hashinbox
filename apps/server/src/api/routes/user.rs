//! `/v1/user`: the logged-in user (always the caller, like `/v1/session`),
//! its password (`PUT`) and its two-factor (TOTP). Any session reads it;
//! only the user's own sessions change it, never a key.

use std::sync::Arc;

use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use utoipa_axum::{router::OpenApiRouter, routes};

use crypto::{random, totp};
use error::{Error, ResultExt as _, bail, ensure};

use super::session::{CreateResponse as IssuedSession, totp_of};
use crate::{
    api::AppState,
    events,
    models::{Session, User, User2fa, UserKey, session::Amr, user, user_2fa},
    usecase::{
        now,
        sessions::{self, TOTP_REQUIRED, reason},
        users,
    },
};

/// The issuer an authenticator app shows for a user's two-factor.
const TOTP_ISSUER: &str = "hashinbox";

pub(super) fn routes() -> OpenApiRouter<Arc<AppState>> {
    OpenApiRouter::new()
        .routes(routes!(read, update))
        .routes(routes!(start_two_factor, stop_two_factor))
        .routes(routes!(confirm_two_factor))
}

/// The caller's own user, to change its password or its two-factor: 403
/// for a key (they are the user's alone), and for a session of the recovery
/// passphrase outside the default organization. A user's login is the same
/// in every organization it is in, so one organization's passphrase does
/// not change it; the default organization's (a self-hosted install's) does,
/// as before. Checked on the session alone, before anything is read, hashed
/// or used.
fn own_user(session: &Session) -> Result<&User, Error> {
    ensure!(
        session.key.is_none(),
        PermissionDenied,
        "a key may not change its user"
    );
    let recovered = session.claims.amr.contains(&Amr::Passphrase);
    ensure!(
        !recovered || session.user.org_id.is_default(),
        PermissionDenied,
        "a recovery passphrase session may not change its user's login"
    );
    Ok(&session.user)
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

/// `GET /v1/user`.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = UserRead)]
struct ReadResponse {
    /// The caller's user.
    user: User,
    /// The calling key, when a key calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    key: Option<UserKey>,
    /// Its two-factor; always present, null: off.
    #[schema(required)]
    two_factor: Option<TwoFactor>,
}

#[utoipa::path(
    get,
    path = "/v1/user",
    operation_id = "own_user_get",
    summary = "Read the logged-in user",
    description = "The caller's user, its scopes and its two-factor; the calling key too, \
        when a key calls.",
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
    let two_factor = dsql::with_conn(&state.db, async |c| {
        user_2fa::db::get(c, &session.user.id).await.optional()
    })
    .await?;
    Ok(Json(ReadResponse {
        user: session.user,
        key: session.key,
        two_factor: two_factor.map(|row| TwoFactor {
            created_at: row.created_at,
            confirmed_at: row.confirmed_at,
        }),
    }))
}

/// `PUT /v1/user` body: what changes.
#[derive(Deserialize, utoipa::ToSchema)]
#[schema(as = UpdateOwnUserRequest)]
#[serde(deny_unknown_fields)]
struct UpdateRequest {
    /// The new password, 8 characters at least; the current one is not
    /// asked.
    #[schema(min_length = 8)]
    password: String,
}

impl UpdateRequest {
    /// Checks the password as at signup ([`user::check_password`]).
    pub(crate) fn validate(&self) -> Result<(), Error> {
        user::check_password(&self.password)
    }
}

#[utoipa::path(
    put,
    path = "/v1/user",
    operation_id = "own_user_update",
    summary = "Change the logged-in user's password",
    description = "Sets a new password, checked as at signup; the current one is not asked, so \
        any session of the user (a passphrase login too) may. Every other session it and its \
        keys issued ends (401); the answer is a fresh session, the caller's scopes and `amr`.",
    request_body = UpdateRequest,
    security(("bearer" = [])),
    responses(
        (status = 200, description = "Changed: a fresh session", body = IssuedSession),
        (status = 400, description = "Malformed body, or a password too short", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "A key calls", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn update(
    session: Session,
    State(state): State<Arc<AppState>>,
    request: Result<Json<UpdateRequest>, JsonRejection>,
) -> Result<Json<IssuedSession>, Error> {
    let user = own_user(&session)?;
    let Json(request) = request?;
    request.validate()?;
    let hash = users::hashed(request.password).await?;
    let at = save_password(&state.db, &session, &hash).await?;
    let (scopes, amr) = (session.claims.scopes.clone(), session.claims.amr.clone());
    let next_second = at.div_euclid(1000) + 1;
    let ttl = sessions::DEFAULT_TTL;
    let id = session.claims.id.clone();
    let (token, issued) = sessions::issue(user, id, scopes, ttl, amr, next_second);
    Ok(Json(IssuedSession::new(
        token,
        issued,
        Some(session.user.clone()),
    )))
}

/// Writes `hash` and invalidates every organization's sessions of `session`'s
/// user in one transaction, returning the invalidation timestamp (Unix ms).
/// Re-checks the user's membership and secret inside the transaction so a
/// user disabled, removed, recreated or logged out while hashing cannot
/// change the shared password or end another organization's sessions.
async fn save_password(db: &crate::db::Db, session: &Session, hash: &str) -> Result<i64, Error> {
    let user = &session.user;
    dsql::with_conn(db, async |c| {
        dsql::begin(c, async |tx| {
            let current = user::db::get(tx, &user.org_id, &user.id).await.optional()?;
            let still_ok = current.is_some_and(|current| {
                current.session_secret == user.session_secret
                    && current.accepts(&session.claims, None)
            });
            ensure!(
                still_ok,
                Unauthenticated,
                reason = reason::SESSION_EXPIRED,
                "the session expired or was ended: log in again"
            );
            let at = now();
            user::db::update_password_hash(tx, &user.id, hash).await?;
            user::db::invalidate_all(tx, &user.id, at).await?;
            Ok::<_, Error>(at)
        })
        .await
    })
    .await
}

/// `POST /v1/user/2fa`.
#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = TwoFactorStarted)]
struct StartResponse {
    /// The `otpauth://` URI for an authenticator app (its QR code).
    uri: String,
}

#[utoipa::path(
    post,
    path = "/v1/user/2fa",
    operation_id = "two_factor_start",
    summary = "Start two-factor",
    description = "A new TOTP secret, pending until its first code is confirmed \
        (`POST /v1/user/2fa/confirm`); starting again replaces a pending one.",
    security(("bearer" = [])),
    responses(
        (status = 201, description = "Started", body = StartResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "A key calls", body = Error),
        (status = 422, description = "Two-factor is on already", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "auth"
)]
async fn start_two_factor(
    session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<(StatusCode, Json<StartResponse>), Error> {
    let user = own_user(&session)?;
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
    path = "/v1/user/2fa/confirm",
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
        (status = 403, description = "A key calls", body = Error),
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
    let user = own_user(&session)?;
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
    path = "/v1/user/2fa",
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
        (status = 403, description = "A key calls", body = Error),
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
    let user = own_user(&session)?;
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
            user::db::invalidate_all(tx, id, now()).await?;
            Ok::<_, Error>(())
        })
        .await
    })
    .await?;
    tracing::info!(target: events::AUTH_2FA_OFF, user = user.id);
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use dsql::prelude::SimpleAsyncConnection as _;

    use super::*;
    use crate::{
        models::{
            Client, Json as DbJson, Organization,
            organization::{self, OrgId},
            session::{Claimed, SessionId},
        },
        tests::support::db::fresh,
    };

    #[tokio::test(flavor = "multi_thread")]
    async fn save_password_rejects_a_session_ended_while_hashing() {
        let (db, _dir) = fresh().await;
        let a = OrgId::parse("a").unwrap();
        let b = OrgId::parse("b").unwrap();
        for (id, domain) in [(&a, "a.example"), (&b, "b.example")] {
            let org = Organization {
                id: id.clone(),
                domain: domain.to_owned(),
                config: DbJson(serde_json::json!({})),
                created_at: 1,
            };
            dsql::with_conn(&db, async |c| organization::db::insert(c, &org).await)
                .await
                .unwrap();
        }
        let scopes: scope::Scopes = "com.hashinbox".parse().unwrap();
        let alice_a = User::new(
            a.clone(),
            "alice@example.com".to_owned(),
            "Alice".to_owned(),
            Some("old-hash".to_owned()),
            scopes.clone(),
            1,
        )
        .unwrap();
        let alice_b = User {
            org_id: b.clone(),
            session_secret: crypto::random::<32>().unwrap().to_vec(),
            ..alice_a.clone()
        };
        dsql::with_conn(&db, async |c| {
            user::db::insert(c, &alice_a).await?;
            user::db::insert_member(c, &alice_a).await?;
            user::db::insert_member(c, &alice_b).await
        })
        .await
        .unwrap();

        let claims = Claimed::new(
            Client::User(alice_a.id.clone()),
            SessionId::new().unwrap(),
            Some(alice_a.id.clone()),
            scopes.clone(),
            1_000,
            600,
        );
        let stale_session = Session {
            claims,
            user: alice_a.clone(),
            key: None,
        };

        let assert_rejected = async || {
            let err = save_password(&db, &stale_session, "new-hash")
                .await
                .unwrap_err();
            assert_eq!(err.kind, error::Kind::Unauthenticated);
            assert_eq!(err.reason.as_deref(), Some(reason::SESSION_EXPIRED));
            let in_b = dsql::with_conn(&db, async |c| user::db::get(c, &b, &alice_a.id).await)
                .await
                .unwrap();
            assert_eq!(in_b.password_hash.as_deref(), Some("old-hash"));
            assert_eq!(in_b.invalidated_at, None);
        };

        // 1. Disabled in org A before commit.
        dsql::with_conn(&db, async |c| {
            user::db::update_disabled_at(c, &a, &alice_a.id, Some(2_000)).await
        })
        .await
        .unwrap();
        assert_rejected().await;
        dsql::with_conn(&db, async |c| {
            user::db::update_disabled_at(c, &a, &alice_a.id, None).await
        })
        .await
        .unwrap();

        // 2. Invalidated in org A before commit.
        dsql::with_conn(&db, async |c| {
            user::db::invalidate(c, &a, &alice_a.id, 1_000_000).await
        })
        .await
        .unwrap();
        assert_rejected().await;

        // 3. Membership removed and recreated with a fresh secret (ABA).
        let mut conn = db.conn().await.unwrap();
        conn.batch_execute(&format!(
            "DELETE FROM organization_user WHERE org_id = 'a' AND user_id = '{}'",
            alice_a.id
        ))
        .await
        .unwrap();
        drop(conn);
        let recreated = User {
            session_secret: crypto::random::<32>().unwrap().to_vec(),
            ..alice_a.clone()
        };
        dsql::with_conn(&db, async |c| user::db::insert_member(c, &recreated).await)
            .await
            .unwrap();
        assert_rejected().await;

        // 4. A session bound to the current membership still commits and
        // invalidates every organization.
        let live_session = Session {
            user: recreated,
            ..stale_session
        };
        let at = save_password(&db, &live_session, "new-hash").await.unwrap();
        let in_b = dsql::with_conn(&db, async |c| user::db::get(c, &b, &alice_a.id).await)
            .await
            .unwrap();
        assert_eq!(in_b.password_hash.as_deref(), Some("new-hash"));
        assert_eq!(in_b.invalidated_at, Some(at));
    }
}
