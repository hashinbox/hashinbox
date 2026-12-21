//! What an endpoint asks for, read from what the middleware found
//! (`api::middleware`): [`Session`] (401 when none), or an `Option` of it;
//! [`OrgId`], the organization of the request's host.

use axum::{
    extract::{FromRequestParts, OptionalFromRequestParts},
    http::request::Parts,
};

use error::Error;

use super::middleware::{AuthMiddleware, OrgMiddleware};
use crate::{
    models::{Session, organization::OrgId},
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

/// The organization of the request's host ([`OrgMiddleware`], on every
/// `/v1/*` route). A route outside it has none: 500.
impl<S: Send + Sync> FromRequestParts<S> for OrgId {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Error> {
        let org = OrgMiddleware::get(parts).map(|org| org.id.clone());
        org.ok_or_else(|| Error::internal("no organization was found for this route"))
    }
}
