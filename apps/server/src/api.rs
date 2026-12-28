//! The HTTP transport: one module per resource, assembled into the router and
//! the OpenAPI document. A handler reads and checks its request, calls one
//! usecase (`crate::usecase`, where the logic is) and answers its result with
//! a status, or its [`error::Error`]. A shape several
//! endpoints share is a model (`crate::models`); each endpoint's own request
//! and response bodies live in its resource file.

mod extract;
mod group;
pub(crate) mod middleware;
mod routes;
mod state;

use std::sync::Arc;

use axum::{
    Extension, Router,
    extract::DefaultBodyLimit,
    response::{IntoResponse as _, Response},
};
use httpio::middleware::{BearerMiddleware, ErrorsMiddleware, Middleware as _, Rejected};

use tower::ServiceBuilder;
use utoipa::OpenApi;

use axum::http::StatusCode;
use serde::Deserialize;
use utoipa::IntoParams;

use error::{Context as _, Error};

pub(crate) use state::AppState;

use crate::{
    models::{Rows, organization::OrgId, session::SKEW},
    usecase::sessions::{BEARER_REQUIRED, reason},
};

/// The document root: title, version, description and servers. Title and
/// description are stated here and the version is this crate's own, so a
/// published contract never carries a dependency's metadata. The title is the
/// contract's published name, not the name of the crate that serves it.
#[derive(OpenApi)]
#[openapi(
    info(
        title = "hashinbox-api",
        description = "The hashinbox HTTP routes and OpenAPI contract over the chain-neutral \
            wallet and index abstractions. An asset is its network's own asset id \
            (`native`, or a token); no chain or asset is named in this contract."
    ),
    servers((url = "/", description = "The hashinbox server's own origin")),
    tags(
        (name = "assets", description = "Configured assets"),
        (name = "wallets", description = "Wallets and balances"),
        (name = "transactions", description = "History and sends, one payment each"),
        (name = "networks", description = "Configured networks, their indexing and RPC nodes"),
        (name = "triggers", description = "Triggers, their runs, and the tags they select by"),
        (name = "jobs", description = "The job queue: indexing, trigger rounds, broadcasts, pruning"),
        (name = "logs", description = "The kept log entries: every one, a network's, a job's"),
        (name = "markets", description = "Market data sources, their price feeds and hourly candles"),
        (name = "stats", description = "What the store holds and its last day"),
        (name = "health", description = "Readiness and indexing state"),
        (name = "auth", description = "Sessions, the logged-in user, users and keys"),
        (name = "settings", description = "The instance's settings"),
        (name = "openapi", description = "This document")
    ),
    modifiers(&Bearer, &Depends)
)]
struct Contract;

/// The `bearer` security scheme every protected route names: a session
/// JWT, the only credential.
struct Bearer;

impl utoipa::Modify for Bearer {
    fn modify(&self, document: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
        let scheme = HttpBuilder::new()
            .scheme(HttpAuthScheme::Bearer)
            .bearer_format("JWT")
            .description(Some(
                "A session's JWT: a login's (`POST /api/session`), or one a key signs itself \
                 (HS256, its secret `his/…` the HMAC key, `kid` its id). Nothing else \
                 authenticates; a key's secret is never sent. A login \
                 also sets it as the cookie `hashinbox_session`, read before `Authorization` and \
                 emptied by the 401 that refuses it. A key's works under `/api/org` only, in its \
                 organization. A password or passphrase login's \
                 session past half its lifetime is renewed on any response but a 401: \
                 response header `X-Session` carries a new JWT (same user, scopes and `amr`, \
                 issued now for the same length) to send from then on, or the cookie is set \
                 again. A key's never is.",
            ))
            .build();
        let components = document.components.get_or_insert_with(Default::default);
        components.add_security_scheme("bearer", SecurityScheme::Http(scheme));
    }
}

/// `x-hashinbox-depends`: the scope dependencies (`auth::DEPENDS`), source
/// → targets, for the clients to expand a session's scopes as the server
/// does.
struct Depends;

impl utoipa::Modify for Depends {
    fn modify(&self, document: &mut utoipa::openapi::OpenApi) {
        let depends: serde_json::Map<String, serde_json::Value> = crate::auth::DEPENDS
            .iter()
            .map(|(source, targets)| ((*source).to_owned(), serde_json::json!(targets)))
            .collect();
        let extensions = document.extensions.get_or_insert_with(Default::default);
        extensions.merge(utoipa::openapi::extensions::Extensions::from_iter([(
            "x-hashinbox-depends",
            depends,
        )]));
    }
}

/// The complete OpenAPI 3 document, without binding a listener.
///
/// `hashinbox openapi` prints exactly this, and `docs/openapi.json`
/// holds the committed copy typed clients are generated from.
#[must_use]
pub(crate) fn openapi() -> utoipa::openapi::OpenApi {
    routes::all().split_for_parts().1
}

/// The complete API router: every route under a 1 MiB body limit, in its
/// request span ([`middleware::SpanMiddleware`]), behind
/// [`ErrorsMiddleware`] (with [`middleware::log_errors`]) and the
/// middleware finding who is calling (`api::middleware`). The OpenAPI
/// contract is built from the same handlers.
pub(crate) fn router(state: Arc<AppState>) -> Router {
    let (routes, contract) = routes::all().split_for_parts();
    // On every route: a token is read and parsed (a malformed or expired one
    // answers 401). Who it is, and where, each route asks for itself.
    let jwt = middleware::SessionJwt::new(jwt_rejected).with_leeway(SKEW);
    let bearer = BearerMiddleware::new(bearer_rejected).with_cookie(state.cookie());
    let layers = ServiceBuilder::new()
        .layer(Extension(state.clone()))
        .layer(bearer.layer())
        .layer(jwt.layer());
    let routes = routes.layer(layers).with_state(state);
    // A larger body is answered 413.
    let routes = routes.layer(DefaultBodyLimit::max(1024 * 1024));
    let routes = routes.layer(Extension(Arc::new(contract)));
    let routes = routes.layer(ErrorsMiddleware::new(middleware::log_errors).layer());
    routes.layer(middleware::SpanMiddleware.layer())
}

/// A malformed `Authorization`: the 401 every bad token answers.
fn bearer_rejected() -> Response {
    Error::unauthenticated(BEARER_REQUIRED).into_response()
}

/// A refused session JWT: 401, `session_expired` when expired.
fn jwt_rejected(why: Rejected) -> Response {
    let error = if why == Rejected::Expired {
        Error::unauthenticated("the session expired or was ended: log in again")
            .with_reason(reason::SESSION_EXPIRED)
    } else {
        Error::unauthenticated(BEARER_REQUIRED)
    };
    error.into_response()
}

/// 201 for what a create made, 200 for what it found already kept.
const fn create_status(created: bool) -> StatusCode {
    if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    }
}

/// The paging query of every list endpoint; its filters, if any, are a
/// query of their own.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct IndexParams {
    /// `next_cursor` of the previous page; absent for the first page.
    cursor: Option<String>,
    /// Page size, 1 to 500.
    #[param(minimum = 1, maximum = 500, default = 100)]
    limit: Option<i64>,
}

impl IndexParams {
    /// The page these ask for ([`dsql::Page::parse`]); a 400 named after
    /// the list's `name` otherwise.
    pub(crate) fn page<K: dsql::Cursor>(&self, name: &str) -> Result<dsql::Page<K>, Error> {
        dsql::Page::parse(self.cursor.as_deref(), self.limit).context(name)
    }
}

/// Whose rows a route above organizations reads.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(crate) struct OrgParams {
    /// Only this organization's, by its id; `none`: only the server's own,
    /// no organization's. Absent: every one.
    org: Option<String>,
}

impl OrgParams {
    /// The rows it asks for; a 400 for what is no organization id.
    pub(crate) fn rows(&self) -> Result<Rows, Error> {
        match self.org.as_deref() {
            None => Ok(Rows::All),
            Some("none") => Ok(Rows::Server),
            Some(org) => Ok(Rows::Of(OrgId::parse(org)?)),
        }
    }
}
