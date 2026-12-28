//! The app's handler of `httpio`'s `ErrorsMiddleware`: an unexpected
//! failure logged at warn, a denied scope at info.

use httpio::middleware::Failed;

use crate::events;

/// An unexpected failure (this server or a dependency failed: a 5xx kind)
/// logged once at warn (`events::API_ERROR`) from the error it carries:
/// its method, matched path, status, kind, reason and cause chain. A
/// client error is not logged, but a request refused for want of a scope
/// is logged `events::AUTH_DENIED`.
pub(crate) fn log_errors(failed: &Failed<'_>) {
    let Failed {
        method,
        path,
        status,
        error,
    } = *failed;
    if error.kind.http_status() >= 500 {
        let (kind, reason) = (error.kind.as_str(), error.reason.as_deref());
        let text = format!("{error:#}");
        tracing::warn!(target: events::API_ERROR, method, path, status, kind, reason, error = text);
    }
    if let Some(denied) = error.find::<scope::Denied>() {
        tracing::info!(target: events::AUTH_DENIED, scope = denied.needed());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use error::Error;

    use axum::{Router, body::Body, routing::get};
    use httpio::middleware::{ErrorsMiddleware, Middleware as _};
    use tower::ServiceExt as _;
    use tracing::instrument::WithSubscriber as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    use super::*;

    /// The lines written, kept.
    #[derive(Clone, Default)]
    struct Written(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Written {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The lines `path` logs, asked through [`log_errors`].
    async fn logged(path: &str) -> Vec<String> {
        async fn missing() -> Result<(), Error> {
            Err(Error::not_found("no such wallet"))
        }
        async fn down() -> Result<(), Error> {
            Err(Error::unavailable("node down"))
        }
        async fn denied() -> Result<(), Error> {
            let needed: scope::Scope = "com.hashinbox.org.wallets:read".parse().unwrap();
            Err(scope::Denied::new(needed).into())
        }
        let router = Router::new()
            .route("/missing/{id}", get(missing))
            .route("/denied", get(denied))
            .route("/down/{id}", get(down))
            .layer(ErrorsMiddleware::new(log_errors).layer());
        let written = Written::default();
        let into = written.clone();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(move || into.clone());
        let request = axum::http::Request::get(path).body(Body::empty()).unwrap();
        router
            .oneshot(request)
            .with_subscriber(tracing_subscriber::registry().with(layer))
            .await
            .unwrap();
        let text = String::from_utf8(written.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    #[tokio::test]
    async fn an_unexpected_failure_is_logged_once_with_its_kind() {
        let lines = logged("/down/w1").await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(events::API_ERROR), "{lines:?}");
        assert!(lines[0].contains("path=\"/down/{id}\""), "{lines:?}");
        assert!(
            lines[0].contains("status=503 kind=\"unavailable\""),
            "{lines:?}"
        );
    }

    #[tokio::test]
    async fn a_client_error_is_not_logged() {
        let lines = logged("/missing/w1").await;
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[tokio::test]
    async fn a_denied_scope_is_logged_auth_denied_with_the_scope() {
        let lines = logged("/denied").await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains(events::AUTH_DENIED), "{lines:?}");
        assert!(
            lines[0].contains("scope=\"com.hashinbox.org.wallets:read\""),
            "{lines:?}"
        );
    }
}
