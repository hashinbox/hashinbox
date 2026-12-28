//! What the API's groups of routes use (`httpio::Router::group`).

use std::sync::Arc;

use httpio::middleware::Middleware as _;
use tower::ServiceBuilder;
use utoipa_axum::router::OpenApiRouter;

use super::{
    AppState,
    middleware::{
        AuthMiddleware, CookieRenewalMiddleware, HeaderRenewalMiddleware, OrgMiddleware,
        XOrgMiddleware,
    },
};

/// The API's router, before its state is given.
pub(crate) type Router = httpio::Router<Arc<AppState>>;

/// The routes of a group, as what it uses takes them.
type Routes = OpenApiRouter<Arc<AppState>>;

/// The organization the request names, parsed, then found.
pub(crate) fn org(routes: Routes) -> Routes {
    let layers = ServiceBuilder::new()
        .layer(XOrgMiddleware.layer())
        .layer(OrgMiddleware.layer());
    routes.layer(layers)
}

/// The session calling, found and checked, in the organization if [`org`]
/// ran before (a key has none elsewhere), and renewed as it came.
pub(crate) fn session(routes: Routes) -> Routes {
    let layers = ServiceBuilder::new()
        .layer(AuthMiddleware.layer())
        .layer(CookieRenewalMiddleware.layer())
        .layer(HeaderRenewalMiddleware.layer());
    routes.layer(layers)
}
