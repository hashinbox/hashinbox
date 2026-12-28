//! The organization a request names, found.

use axum::{extract::Request, middleware::Next, response::Response};
use error::{Error, ResultExt as _, ensure};
use httpio::middleware::{HasExtensions, Middleware};

use super::XOrgMiddleware;
use crate::{
    api::AppState,
    models::organization::{self, OrgId, Organization},
};

/// The message of an organization not there, or not the caller's: 404, the
/// same for both.
pub(crate) const UNKNOWN: &str = "unknown organization";

/// Named id to organization: puts the [`Organization`] that the id
/// [`XOrgMiddleware`] parsed names in the request; none named: `default` on a
/// server of one organization, else none, which passes. 404 when unknown;
/// 400 when a server of one organization is asked for another (someone
/// forgot `--multitenant`). It says where, never who, nor whether the route
/// cares: a handler asking for it does (`api::extract`).
#[derive(Clone)]
pub(crate) struct OrgMiddleware;

impl OrgMiddleware {
    /// The organization `request` names, if any.
    pub(crate) fn get(request: &impl HasExtensions) -> Option<&Organization> {
        request.extensions().get()
    }

    /// The organization `named`, if any.
    async fn find(state: &AppState, named: Option<OrgId>) -> Result<Option<Organization>, Error> {
        let single = state.multitenant.is_none();
        let Some(id) = named.or_else(|| single.then(OrgId::default_org)) else {
            return Ok(None);
        };
        ensure!(
            !single || id == OrgId::default_org(),
            InvalidArgument,
            "this server has one organization: X-Org needs --multitenant"
        );
        let kept = dsql::with_conn(&state.db, async |c| {
            organization::db::get(c, &id).await.optional()
        });
        let org = kept.await?.ok_or_else(|| Error::not_found(UNKNOWN))?;
        Ok(Some(org))
    }
}

impl Middleware for OrgMiddleware {
    type Output = Result<Response, Error>;

    async fn run(self, mut request: Request, next: Next) -> Result<Response, Error> {
        let named = XOrgMiddleware::get(&request).cloned();
        if let Some(org) = Self::find(&*AppState::of(&request)?, named).await? {
            request.extensions_mut().insert(org);
        }
        Ok(next.run(request).await)
    }
}
