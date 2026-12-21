//! Who is calling (design 096): small middleware, one job each, a struct
//! applied with `httpio::middleware::Middleware::layer`, composed in
//! `api::router` (outermost first): [`SpanMiddleware`] (the request's
//! span), `httpio`'s `ErrorsMiddleware` (with
//! [`log_errors`]), [`OrgMiddleware`] (on `/v1/*`: the request's organization),
//! `BearerMiddleware` and [`SessionJwt`] (the JWT parsed,
//! its times checked), then [`AuthMiddleware`] (the session, its user or key read,
//! its signature checked) and [`RenewalMiddleware`]. Each auth middleware passes
//! a request without what it looks for; only an invalid value supplied stops one
//! (401). The routes outside an organization (`/health`, `/openapi.json`) stop
//! after the JWT is parsed: nobody is looked up there.
//! What one puts in the request is read with its `get`. A handler
//! asks for what it needs (`api::extract`): `Session` answers
//! 401 when there is none. Which scope a route needs is the route's
//! (`scope::require!`, which `#[scope::utoipa]` reads).

mod auth;
mod log_errors;
mod org;
mod renewal;
mod span;

pub(crate) use auth::AuthMiddleware;
pub(crate) use log_errors::log_errors;
pub(crate) use org::OrgMiddleware;
pub(crate) use renewal::RenewalMiddleware;
pub(crate) use span::SpanMiddleware;

/// The bearer session JWT parsed ([`crate::models::session::Claims`]).
pub(crate) type SessionJwt = httpio::middleware::JwtMiddleware<crate::models::session::Claims>;
