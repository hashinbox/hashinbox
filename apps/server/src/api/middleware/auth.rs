//! Authentication: the [`Session`] a session JWT names (its user, or key),
//! checked against the store.

use axum::{
    extract::Request,
    middleware::Next,
    response::{IntoResponse as _, Response},
};
use httpio::middleware::{BearerMiddleware, HasExtensions, Middleware, Parsed, jwt};

use error::{Error, bail, ensure};

use super::{OrgMiddleware, SessionJwt};
use crate::{
    api::AppState,
    models::{
        Session,
        organization::OrgId,
        session::{self, Claimed, Claims},
    },
    usecase::{
        self,
        sessions::{BEARER_REQUIRED, reason},
    },
};

/// The session found.
#[derive(Clone)]
struct Found(Session);

/// Claims to session: the parsed session JWT ([`SessionJwt`]) read as its
/// [`Session`], in the request's organization if it has one
/// ([`OrgMiddleware`]; one read, its own connection), its signature checked
/// with the session's secret, it accepted, its `session`, `user`, `key` and
/// `sub` recorded on the request's span ([`super::SpanMiddleware`]). No JWT
/// passes (a handler needing a session answers 401); refused is 401,
/// `session_expired` when no longer accepted; the
/// cookie it came in is cleared ([`BearerMiddleware::refuse`]).
#[derive(Clone)]
pub(crate) struct AuthMiddleware;

impl AuthMiddleware {
    /// The session `parsed` is, in `org` if the request has one, checked.
    async fn find(
        state: &AppState,
        parsed: &Parsed<Claims>,
        org: Option<&OrgId>,
    ) -> Result<Session, Error> {
        let Some(claims) = Claimed::parse(parsed) else {
            bail!(Unauthenticated, "{BEARER_REQUIRED}");
        };
        let found = dsql::with_conn(&state.db, async |c| session::db::get(c, org, claims).await);
        let Some(session) = found.await? else {
            bail!(Unauthenticated, "{BEARER_REQUIRED}");
        };
        ensure!(
            jwt::verify(&parsed.token, session.secret()),
            Unauthenticated,
            "{BEARER_REQUIRED}"
        );
        ensure!(
            session.accepts(usecase::now()),
            Unauthenticated,
            reason = reason::SESSION_EXPIRED,
            "the session expired or was ended: log in again"
        );
        Ok(session)
    }

    /// The checked session.
    pub(crate) fn get(request: &impl HasExtensions) -> Option<&Session> {
        let found = request.extensions().get::<Found>()?;
        Some(&found.0)
    }
}

impl Middleware for AuthMiddleware {
    type Output = Result<Response, Error>;

    async fn run(self, mut request: Request, next: Next) -> Result<Response, Error> {
        let Some(parsed) = SessionJwt::get(&request).cloned() else {
            return Ok(next.run(request).await);
        };
        let org = OrgMiddleware::get(&request).map(|org| org.id.clone());
        let state = AppState::of(&request)?;
        let session = match Self::find(&state, &parsed, org.as_ref()).await {
            Ok(session) => session,
            Err(error) => return Ok(BearerMiddleware::refuse(&request, error.into_response())),
        };
        record(&session);
        request.extensions_mut().insert(Found(session));
        Ok(next.run(request).await)
    }
}

/// `session`'s id, user, key and `sub` on the current (the request's) span.
fn record(session: &Session) {
    let span = tracing::Span::current();
    span.record("session", tracing::field::display(&session.claims.id));
    span.record("user", session.user.id.as_str());
    if let Some(key) = &session.key {
        span.record("key", key.id.as_str());
    }
    if let Some(sub) = &session.claims.sub {
        span.record("sub", sub.as_str());
    }
}
