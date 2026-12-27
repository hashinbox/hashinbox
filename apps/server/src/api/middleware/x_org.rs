//! The organization a request names.

use axum::{
    extract::Request,
    http::{HeaderMap, HeaderName},
    middleware::Next,
    response::Response,
};
use error::{Error, Kind, Wrap as _, ensure};
use httpio::middleware::{HasExtensions, Middleware};

use crate::models::organization::OrgId;

/// The request header naming its organization, set by the proxy in front.
const X_ORG: HeaderName = HeaderName::from_static("x-org");

/// Puts the id `X-Org` names in the request, parsed, not looked up. None
/// passes; a malformed or a second one is a 400.
#[derive(Clone)]
pub(crate) struct XOrgMiddleware;

impl XOrgMiddleware {
    /// The id `request` names, if any.
    pub(crate) fn get(request: &impl HasExtensions) -> Option<&OrgId> {
        request.extensions().get()
    }
}

/// The id `headers` name, if any.
fn named(headers: &HeaderMap) -> Result<Option<OrgId>, Error> {
    let mut sent = headers.get_all(X_ORG).iter();
    let Some(name) = sent.next() else {
        return Ok(None);
    };
    ensure!(sent.next().is_none(), InvalidArgument, "one X-Org only");
    let name = name.to_str().wrap(Kind::InvalidArgument)?;
    OrgId::parse(name).map(Some)
}

impl Middleware for XOrgMiddleware {
    type Output = Result<Response, Error>;

    async fn run(self, mut request: Request, next: Next) -> Result<Response, Error> {
        if let Some(id) = named(request.headers())? {
            request.extensions_mut().insert(id);
        }
        Ok(next.run(request).await)
    }
}
