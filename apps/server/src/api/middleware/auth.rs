//! Authentication: the [`Session`] a session JWT names (its user, or key),
//! checked against the store.

use std::sync::Arc;

use axum::{extract::Request, middleware::Next, response::Response};
use httpio::middleware::{HasExtensions, Middleware, jwt};

use error::{Error, bail, ensure};

use super::{OrgMiddleware, SessionJwt};
use crate::{
    api::AppState,
    auth,
    models::{
        Session,
        session::{self, Claimed},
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
/// [`Session`] in the request's organization ([`OrgMiddleware`]; one read,
/// its own connection), its signature checked with the session's secret
/// there (so a session of another organization is refused), it accepted,
/// its scopes expanded
/// (`auth::DEPENDS`), its `session`, `user`, `key` and `sub` recorded on
/// the request's span ([`super::SpanMiddleware`]). No JWT passes (a handler needing a session answers
/// 401); refused is 401, `session_expired` when no longer accepted.
#[derive(Clone)]
pub(crate) struct AuthMiddleware {
    state: Arc<AppState>,
}

impl AuthMiddleware {
    /// Reads `state`'s store.
    pub(crate) const fn new(state: Arc<AppState>) -> Self {
        Self { state }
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
        let Some(claims) = Claimed::parse(&parsed) else {
            bail!(Unauthenticated, "{BEARER_REQUIRED}");
        };
        // A caller is a user of one organization: without one, nobody.
        let Some(org) = OrgMiddleware::get(&request).cloned() else {
            bail!(Internal, "no organization was found for this route");
        };
        let found = dsql::with_conn(&self.state.db, async |c| {
            session::db::get(c, &org.id, claims).await
        });
        let Some(mut session) = found.await? else {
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
        session.claims.scopes = auth::expanded(&session.claims.scopes);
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
