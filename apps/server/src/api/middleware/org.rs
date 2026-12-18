//! Organization lookup: reads the request's host (URI authority and `Host`,
//! rejecting mismatches or duplicate `Host` headers) and finds its
//! [`Organization`] row before auth runs.

use std::{borrow::Cow, sync::Arc};

use axum::{
    extract::Request,
    http::{header::HOST, uri::Authority},
    middleware::Next,
    response::Response,
};
use error::{Error, bail};
use httpio::middleware::Middleware;

use crate::{
    api::AppState,
    models::{
        Organization,
        organization::{self, CATCH_ALL},
    },
};

/// The organization found for the request.
#[derive(Clone)]
struct Found(
    #[allow(dead_code, reason = "no route reads the resolved organization yet")] Arc<Organization>,
);

/// A request whose host headers contradict each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BadHost {
    /// More than one `Host` header was sent (RFC 9112 §3.2).
    Duplicate,
    /// Request URI authority and `Host` disagreed (stricter than RFC 9112
    /// §3.2.2, enforcing §3.2's client requirement).
    Mismatch,
}

/// Looks up the request's [`Organization`] from its host (exact domain, or the
/// catch-all `*` row), records `org` on the request's span
/// ([`super::SpanMiddleware`]), and stores it in request extensions. Answers
/// 400 on duplicate or conflicting hosts and 404 when no organization matches.
#[derive(Clone)]
pub(crate) struct OrgMiddleware {
    state: Arc<AppState>,
}

impl OrgMiddleware {
    /// Reads `state`'s store.
    pub(crate) const fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }

    /// The resolved organization.
    #[cfg(test)]
    pub(crate) fn get(
        request: &impl httpio::middleware::HasExtensions,
    ) -> Option<&Arc<Organization>> {
        let found = request.extensions().get::<Found>()?;
        Some(&found.0)
    }

    /// Reads the request's normalized host from the URI authority and `Host`
    /// header. Duplicate `Host` headers return `Err(BadHost::Duplicate)`. When
    /// both URI authority and `Host` are present, their normalized values
    /// (including `None` for unparseable or `*` values) must match or
    /// `Err(BadHost::Mismatch)` is returned. When neither is sent, or only one
    /// is sent and does not normalize to a host, returns `Ok(None)` so
    /// self-hosted installs with a `*` row keep working while cloud installs
    /// without `*` answer 404.
    fn host(request: &Request) -> Result<Option<Cow<'_, str>>, BadHost> {
        let mut headers = request.headers().get_all(HOST).iter();
        let header = headers.next();
        if headers.next().is_some() {
            return Err(BadHost::Duplicate);
        }
        let uri = request.uri().authority().map(authority_host);
        let hdr = header.map(|value| {
            Authority::try_from(value.as_bytes())
                .ok()
                .and_then(|authority| {
                    authority_host(&authority).map(|host| Cow::Owned(host.into_owned()))
                })
        });
        match (uri, hdr) {
            (Some(uri), Some(hdr)) => {
                if uri.as_deref() != hdr.as_deref() {
                    return Err(BadHost::Mismatch);
                }
                Ok(uri)
            }
            (Some(uri), None) => Ok(uri),
            (None, Some(hdr)) => Ok(hdr),
            (None, None) => Ok(None),
        }
    }
}

/// The normalized host of `authority`, ignoring userinfo authorities (`user@host`).
fn authority_host(authority: &Authority) -> Option<Cow<'_, str>> {
    if authority.as_str().contains('@') {
        return None;
    }
    organization::normalize_host(authority.host())
}

impl Middleware for OrgMiddleware {
    type Output = Result<Response, Error>;

    async fn run(self, mut request: Request, next: Next) -> Result<Response, Error> {
        let host = match Self::host(&request) {
            Ok(host) => host,
            Err(BadHost::Duplicate) => bail!(InvalidArgument, "multiple Host headers"),
            Err(BadHost::Mismatch) => {
                bail!(
                    InvalidArgument,
                    "conflicting Host and request URI authority"
                )
            }
        };
        let rows = dsql::with_conn(&self.state.db, async |c| match host.as_deref() {
            Some(host) => organization::db::find_by_domains(c, &[host, CATCH_ALL]).await,
            None => organization::db::find_by_domains(c, &[CATCH_ALL]).await,
        })
        .await?;
        let Some(org) = Organization::pick(rows, host.as_deref()) else {
            bail!(NotFound, "unknown organization");
        };
        let org = Arc::new(org);
        tracing::Span::current().record("org", org.id.as_str());
        request.extensions_mut().insert(Found(org));
        Ok(next.run(request).await)
    }
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request};

    use super::{BadHost, OrgMiddleware};

    #[test]
    fn host_checks_uri_authority_and_host_header() {
        let req = Request::builder()
            .uri("/v1/version")
            .body(Body::empty())
            .unwrap();
        assert_eq!(OrgMiddleware::host(&req), Ok(None));

        let req = Request::builder()
            .uri("/v1/version")
            .header("host", "upcomers.hashinbox.cloud:443")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            OrgMiddleware::host(&req).as_ref().map(Option::as_deref),
            Ok(Some("upcomers.hashinbox.cloud"))
        );

        let req = Request::builder()
            .uri("https://exalted.hashinbox.cloud:8443/v1/version")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            OrgMiddleware::host(&req).as_ref().map(Option::as_deref),
            Ok(Some("exalted.hashinbox.cloud"))
        );

        let matching = Request::builder()
            .uri("https://exalted.hashinbox.cloud:8443/v1/version")
            .header("host", "EXALTED.HASHINBOX.CLOUD.:443")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            OrgMiddleware::host(&matching)
                .as_ref()
                .map(Option::as_deref),
            Ok(Some("exalted.hashinbox.cloud"))
        );

        let mismatch = Request::builder()
            .uri("https://exalted.hashinbox.cloud:8443/v1/version")
            .header("host", "upcomers.hashinbox.cloud")
            .body(Body::empty())
            .unwrap();
        assert_eq!(OrgMiddleware::host(&mismatch), Err(BadHost::Mismatch));

        let docker = Request::builder()
            .uri("/v1/version")
            .header("host", "hashinbox_app:8080")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            OrgMiddleware::host(&docker).as_ref().map(Option::as_deref),
            Ok(Some("hashinbox_app"))
        );

        for unmatched in ["", "*", "bad/path", "user@upcomers.hashinbox.cloud"] {
            let req = Request::builder()
                .uri("/v1/version")
                .header("host", unmatched)
                .body(Body::empty())
                .unwrap();
            assert_eq!(OrgMiddleware::host(&req), Ok(None), "host={unmatched:?}");
        }

        let dup = Request::builder()
            .uri("/v1/version")
            .header("host", "a.hashinbox.cloud")
            .header("host", "b.hashinbox.cloud")
            .body(Body::empty())
            .unwrap();
        assert_eq!(OrgMiddleware::host(&dup), Err(BadHost::Duplicate));
    }
}
