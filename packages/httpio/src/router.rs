//! Routes grouped by the middleware they share, as in Go's chi.

use utoipa::openapi::OpenApi;
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouter};

/// What a group uses: adds its middleware to the routes given.
pub type Use<S> = fn(OpenApiRouter<S>) -> OpenApiRouter<S>;

/// A router and the `OpenAPI` document of its routes, changed in place.
pub struct Router<S>(OpenApiRouter<S>);

impl<S: Clone + Send + Sync + 'static> Router<S> {
    /// A router with no routes, its document starting as `document`.
    #[must_use]
    pub fn new(document: OpenApi) -> Self {
        Self(OpenApiRouter::with_openapi(document))
    }

    /// Adds the routes of one path.
    pub fn routes(&mut self, routes: UtoipaMethodRouter<S>) {
        self.change(|router| router.routes(routes));
    }

    /// Adds the routes `add` adds, each behind `uses`, run in the order
    /// listed. The router's other routes are not touched.
    pub fn group<const N: usize>(&mut self, uses: [Use<S>; N], add: impl FnOnce(&mut Self)) {
        let mut group = Self(OpenApiRouter::new());
        add(&mut group);
        // The last layer added is the first to run.
        let uses = uses.into_iter().rev();
        let routes = uses.fold(group.0, |routes, with| with(routes));
        self.change(|router| router.merge(routes));
    }

    /// axum's router, and the document.
    pub fn split_for_parts(self) -> (axum::Router<S>, OpenApi) {
        self.0.split_for_parts()
    }

    /// axum's router is replaced, never changed: taken out, and what `with`
    /// makes of it put back.
    fn change(&mut self, with: impl FnOnce(OpenApiRouter<S>) -> OpenApiRouter<S>) {
        let router = std::mem::replace(&mut self.0, OpenApiRouter::new());
        self.0 = with(router);
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, to_bytes},
        extract::Request,
        http::HeaderMap,
        middleware::{Next, from_fn},
    };
    use tower::ServiceExt as _;
    use utoipa_axum::routes;

    use super::*;

    /// What ran before the handler, in order.
    fn ran(headers: &HeaderMap) -> String {
        let ran = headers.get_all("ran").iter();
        ran.filter_map(|name| name.to_str().ok()).collect()
    }

    #[utoipa::path(get, path = "/both", responses((status = 200)))]
    async fn both(headers: HeaderMap) -> String {
        ran(&headers)
    }

    #[utoipa::path(get, path = "/one", responses((status = 200)))]
    async fn one(headers: HeaderMap) -> String {
        ran(&headers)
    }

    #[utoipa::path(get, path = "/none", responses((status = 200)))]
    async fn none(headers: HeaderMap) -> String {
        ran(&headers)
    }

    fn a(routes: OpenApiRouter<()>) -> OpenApiRouter<()> {
        routes.layer(from_fn(async |mut request: Request, next: Next| {
            request.headers_mut().append("ran", "a".parse().unwrap());
            next.run(request).await
        }))
    }

    fn b(routes: OpenApiRouter<()>) -> OpenApiRouter<()> {
        routes.layer(from_fn(async |mut request: Request, next: Next| {
            request.headers_mut().append("ran", "b".parse().unwrap());
            next.run(request).await
        }))
    }

    #[tokio::test]
    async fn a_group_runs_what_it_uses_in_order_on_its_own_routes() {
        let mut router = Router::new(OpenApi::default());
        router.group([a, b], |r| r.routes(routes!(both)));
        router.group([b], |r| r.routes(routes!(one)));
        router.routes(routes!(none));
        let (router, document) = router.split_for_parts();
        for (path, expected) in [("/both", "ab"), ("/one", "b"), ("/none", "")] {
            let request = Request::get(path).body(Body::empty()).unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            let body = to_bytes(response.into_body(), 64).await.unwrap();
            assert_eq!(body, expected, "{path}");
            assert!(document.paths.paths.contains_key(path), "{path}");
        }
    }
}
