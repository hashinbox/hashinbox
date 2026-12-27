//! Who is calling, and where (design 096): small middleware, one job each, a
//! struct applied with `httpio::middleware::Middleware::layer`. Each puts what
//! it finds in the request, read with its `get`, passes a request without
//! what it looks for, and stops one whose value is wrong. None knows a route.
//!
//! On every route (`api::router`), outermost first: [`SpanMiddleware`] (the
//! request's span), `httpio`'s `ErrorsMiddleware` (with [`log_errors`]),
//! `BearerMiddleware` (the token: the cookie's, else `Authorization`'s) and
//! [`SessionJwt`] (the JWT parsed, its times checked).
//!
//! On the groups of routes that use them (`api::group`):
//!
//! - `org`: [`XOrgMiddleware`] (the id `X-Org` names, parsed), then
//!   [`OrgMiddleware`] (the organization, found);
//! - `session`: [`AuthMiddleware`] (the session, its user or key read, its
//!   signature checked), then [`CookieRenewalMiddleware`] or
//!   [`HeaderRenewalMiddleware`], as it came.
//!
//! The handler asks for what it needs and refuses its absence
//! (`api::extract`), so a route without its group is closed, not open. Which
//! scope it needs is its own too (`scope::require!`, which
//! `#[scope::utoipa]` reads).

mod auth;
mod log_errors;
mod org;
mod renewal;
mod span;
mod x_org;

pub(crate) use auth::AuthMiddleware;
pub(crate) use log_errors::log_errors;
pub(crate) use org::{OrgMiddleware, UNKNOWN};
pub(crate) use renewal::{CookieRenewalMiddleware, HeaderRenewalMiddleware};
pub(crate) use span::SpanMiddleware;
pub(crate) use x_org::XOrgMiddleware;

/// The bearer session JWT parsed ([`crate::models::session::Claims`]).
pub(crate) type SessionJwt = httpio::middleware::JwtMiddleware<crate::models::session::Claims>;
