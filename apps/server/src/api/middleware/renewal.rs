//! A login's session renewed, and answered as it came: in the cookie, or as
//! the `X-Session` response header.

use axum::{
    extract::Request,
    http::{HeaderName, HeaderValue, StatusCode},
    middleware::Next,
    response::Response,
};

use httpio::middleware::{BearerMiddleware, Middleware, Parsed};

use super::{AuthMiddleware, SessionJwt};
use crate::{
    models::{
        Client, Session,
        session::{Amr, Claimed, Claims},
    },
    usecase::{self, sessions},
};

/// The response header carrying a renewed session's JWT.
const X_SESSION: HeaderName = HeaderName::from_static("x-session");

/// Renews a session that came in the cookie ([`due`]): the response sets the
/// cookie again. Any other passes.
#[derive(Clone)]
pub(crate) struct CookieRenewalMiddleware;

impl Middleware for CookieRenewalMiddleware {
    type Output = Response;

    async fn run(self, request: Request, next: Next) -> Response {
        let Some(cookie) = BearerMiddleware::cookie(&request) else {
            return next.run(request).await;
        };
        let renewed = due(&request).and_then(|(token, ttl)| cookie.set(&token, ttl).ok());
        let response = next.run(request).await;
        with(response, renewed.map(|[header]| header))
    }
}

/// Renews a session that came in `Authorization` ([`due`]): the response
/// carries the new JWT as `X-Session`. Any other passes.
#[derive(Clone)]
pub(crate) struct HeaderRenewalMiddleware;

impl Middleware for HeaderRenewalMiddleware {
    type Output = Response;

    async fn run(self, request: Request, next: Next) -> Response {
        if BearerMiddleware::cookie(&request).is_some() {
            return next.run(request).await;
        }
        let renewed = due(&request).and_then(|(token, _)| HeaderValue::from_str(&token).ok());
        let response = next.run(request).await;
        with(response, renewed.map(|token| (X_SESSION, token)))
    }
}

/// `response` with `renewed`, unless it is a 401 or its handler set that
/// header itself.
fn with(mut response: Response, renewed: Option<(HeaderName, HeaderValue)>) -> Response {
    if let Some((name, value)) = renewed
        && response.status() != StatusCode::UNAUTHORIZED
    {
        response.headers_mut().entry(name).or_insert(value);
    }
    response
}

/// `request`'s session issued again ([`renew`]), if it has one and it is
/// due. Asked before the handler runs, so a logout everywhere the handler
/// does ends the new one too.
fn due(request: &Request) -> Option<(String, i64)> {
    let session = AuthMiddleware::get(request)?;
    let parsed = SessionJwt::get(request)?;
    renew(session, parsed, usecase::now().div_euclid(1000))
}

/// The JWT of `session` (`parsed`, its scopes as signed) issued
/// again at `now` (Unix seconds), when it is a user's login past half its
/// lifetime; and its length, seconds. No absolute limit: a session in use
/// slides on.
fn renew(session: &Session, parsed: &Parsed<Claims>, now: i64) -> Option<(String, i64)> {
    let claims = Claimed::parse(parsed)?;
    let login = claims
        .amr
        .iter()
        .any(|amr| matches!(amr, Amr::Pwd | Amr::Passphrase));
    let ttl = claims.expires_at - claims.issued_at;
    let past_half = 2 * (now - claims.issued_at) > ttl;
    let due = matches!(claims.client, Client::User(_)) && login && past_half;
    due.then(|| {
        let (user, scopes, amr) = (&session.user, claims.scopes, claims.amr);
        let (token, _) = sessions::issue(user, claims.id, scopes, ttl, amr, now);
        (token, ttl)
    })
}
