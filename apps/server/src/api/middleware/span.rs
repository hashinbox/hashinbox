//! The request's span: every event logged while serving it carries its
//! `method` and `path`, its `org` once its handler asks for it (`api::extract`),
//! and, once [`super::AuthMiddleware`] accepts its session, `session` (its
//! id), `user`, `key` and `sub`.

use axum::{
    extract::{MatchedPath, Request},
    middleware::Next,
    response::Response,
};
use httpio::middleware::Middleware;
use tracing::{Instrument as _, field::Empty};

/// Runs the request in its `request` span: `method`, `path` (the matched
/// route, else the URI's), and the org and session fields, empty until
/// recorded.
#[derive(Clone, Copy)]
pub(crate) struct SpanMiddleware;

impl Middleware for SpanMiddleware {
    type Output = Response;

    async fn run(self, request: Request, next: Next) -> Response {
        let matched = request.extensions().get::<MatchedPath>();
        let path = matched.map_or_else(|| request.uri().path(), MatchedPath::as_str);
        let span = tracing::info_span!(
            "request",
            method = %request.method(),
            path,
            org = Empty,
            session = Empty,
            user = Empty,
            key = Empty,
            sub = Empty,
        );
        next.run(request).instrument(span).await
    }
}
