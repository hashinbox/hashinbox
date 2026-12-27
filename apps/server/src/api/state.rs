//! What the routes run on: the application state `main` builds once and
//! [`super::router`] hands every handler. A plain struct of fields; the behavior
//! belongs to the models and the SDK values it holds.

use std::sync::Arc;

use error::Error;
use httpio::middleware::HasExtensions;

/// The container, the database and the job queue on it.
pub(crate) struct AppState {
    /// Every organization's running networks: services and transports,
    /// wallets, broadcast, stats.
    pub(crate) containers: Arc<crate::usecase::Containers>,
    /// The database every model reads and writes.
    pub(crate) db: crate::db::Db,
    /// The job queue: sends are enqueued, jobs read.
    pub(crate) queue: crate::usecase::tasks::Queue,
    /// The live feed of kept log entries, streamed.
    pub(crate) logs: crate::usecase::logs::Feed,
    /// The markets' newest candles, in memory (the market job's).
    pub(crate) candles: crate::models::market_candle_1h::MarketCandles1hExchangeAssetMapCached,
    /// The domain organizations are subdomains of (`--multitenant`), the
    /// session cookie's too; `None`: one organization, `default`.
    pub(crate) multitenant: Option<String>,
    /// Whether a user exists: false until the root is created (then
    /// `/api/version` drops `missing_root`); once true, never read again.
    pub(crate) root_exists: std::sync::atomic::AtomicBool,
    /// How event streams are answered: their lifetime (shorter in tests),
    /// keep-alive and reconnect.
    pub(crate) stream: httpio::sse::SseStream,
}

impl AppState {
    /// The state `request` runs on, put in every one by [`super::router`]: a
    /// middleware's, a route naming its own having none at hand.
    pub(crate) fn of(request: &impl HasExtensions) -> Result<Arc<Self>, Error> {
        let state = request.extensions().get::<Arc<Self>>().cloned();
        state.ok_or_else(|| Error::internal("the request carries no state"))
    }

    /// The cookie a browser keeps its session in: this host's, or the
    /// multitenant domain's and its subdomains'.
    pub(crate) fn cookie(&self) -> httpio::Cookie {
        httpio::Cookie::new("hashinbox_session").with_domain(self.multitenant.clone())
    }
}
