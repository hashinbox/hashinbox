//! What an endpoint asks for, read from what the middleware found
//! (`api::middleware`), and refused here when it is not there: [`Session`],
//! [`Organization`], or its [`OrgId`] alone.

use axum::{
    extract::{FromRequestParts, OptionalFromRequestParts},
    http::request::Parts,
};

use error::{Error, ensure};

use super::middleware::{AuthMiddleware, OrgMiddleware, UNKNOWN};
use crate::{
    models::{
        Session,
        organization::{OrgId, Organization},
    },
    usecase::sessions::BEARER_REQUIRED,
};

/// The checked session; 401 when none.
impl<S: Send + Sync> FromRequestParts<S> for Session {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Error> {
        let session = AuthMiddleware::get(parts).cloned();
        session.ok_or_else(|| Error::unauthenticated(BEARER_REQUIRED))
    }
}

/// The checked session, if a token was sent.
impl<S: Send + Sync> OptionalFromRequestParts<S> for Session {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Option<Self>, Error> {
        Ok(AuthMiddleware::get(parts).cloned())
    }
}

/// The organization the request is in, from here on named on its span
/// (`api::middleware::SpanMiddleware`): what is logged is its own. 400 when
/// the request names none; 404 when its session may not act there
/// ([`Session::enters`]), as when there is no such organization.
impl<S: Send + Sync> FromRequestParts<S> for Organization {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Error> {
        let org = OrgMiddleware::get(parts).cloned();
        let org =
            org.ok_or_else(|| Error::invalid_argument("X-Org is required: the organization's id"))?;
        tracing::Span::current().record("org", org.id.as_str());
        ensure!(
            AuthMiddleware::get(parts).is_none_or(Session::enters),
            NotFound,
            "{UNKNOWN}"
        );
        Ok(org)
    }
}

/// The organization the request names, if any, whoever asks and nothing
/// logged as its own: a login's.
impl<S: Send + Sync> OptionalFromRequestParts<S> for Organization {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Option<Self>, Error> {
        Ok(OrgMiddleware::get(parts).cloned())
    }
}

/// The id of the [`Organization`] the request is in.
impl<S: Send + Sync> FromRequestParts<S> for OrgId {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Error> {
        let org = <Organization as FromRequestParts<S>>::from_request_parts(parts, state).await?;
        Ok(org.id)
    }
}
