//! Organization lookup: reads the request's host (URI authority first per RFC
//! 9112 §3.2.2, then `Host`) and finds its [`Organization`] row before auth
//! runs.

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
    #[allow(dead_code, reason = "read by org extractors in PR 2 and org tests")] Arc<Organization>,
);

/// More than one `Host` header was sent (RFC 9112 §3.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DuplicateHost;

/// Looks up the request's [`Organization`] from its host (exact domain, or the
/// catch-all `*` row), records `org` on the request's span
/// ([`super::SpanMiddleware`]), and stores it in request extensions. Answers
/// 400 on duplicate `Host` headers and 404 when no organization matches.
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

    /// Reads the request's normalized host: URI authority first (RFC 9112
    /// §3.2.2), then the single `Host` header. A missing or unparseable host
    /// returns `Ok(None)` so self-hosted installs with a `*` row keep working
    /// while cloud installs without `*` answer 404.
    fn host(request: &Request) -> Result<Option<Cow<'_, str>>, DuplicateHost> {
        let mut headers = request.headers().get_all(HOST).iter();
        let header = headers.next();
        if headers.next().is_some() {
            return Err(DuplicateHost);
        }
        if let Some(authority) = request.uri().authority() {
            return Ok(authority_host(authority));
        }
        let Some(header) = header else {
            return Ok(None);
        };
        let Ok(authority) = Authority::try_from(header.as_bytes()) else {
            return Ok(None);
        };
        Ok(authority_host(&authority).map(|host| Cow::Owned(host.into_owned())))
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
            Err(DuplicateHost) => bail!(InvalidArgument, "multiple Host headers"),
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

    use super::{DuplicateHost, OrgMiddleware};

    #[test]
    fn host_reads_uri_authority_before_host_header() {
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
            .header("host", "upcomers.hashinbox.cloud")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            OrgMiddleware::host(&req).as_ref().map(Option::as_deref),
            Ok(Some("exalted.hashinbox.cloud"))
        );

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
        assert_eq!(OrgMiddleware::host(&dup), Err(DuplicateHost));
    }
}
