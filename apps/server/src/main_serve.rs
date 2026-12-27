//! `hashinbox serve`: opens the database (starting its Postgres when its URL
//! names an embedded one), builds the container (`base::Container`) of every
//! `enabled` `network` row, each network over its stored nodes (`usecase::Transport`)
//! and built by its chain, registered here (the only module that names a
//! chain crate); runs the workers (each network's indexer, the send queue)
//! and serves the public HTTP API (`api`, which names no chain and no
//! database) beside the browser page (`ui`).

use std::{net::SocketAddr, sync::Arc, time::Duration};

use base::Container;
use tasks::Executor;
use tracing::{Level, Metadata, Subscriber, level_filters::LevelFilter};
use tracing_subscriber::{
    EnvFilter, Layer,
    filter::{FilterExt as _, filter_fn},
    layer::SubscriberExt as _,
};

use crate::{
    api::{self, AppState},
    config::AnyError,
    db::Db,
    events, models, ui,
    usecase::{
        self,
        logs::{DbLayer, Feed, Line},
        market, workers,
    },
};

/// How often due jobs are looked for without a write.
const TICK: Duration = Duration::from_secs(1);

/// What the server runs on.
pub(crate) struct Serve {
    /// The database `migration` made.
    pub(crate) db: dsql::Url,
    /// The address the API listens on.
    pub(crate) bind: SocketAddr,
    /// Where the browser page sends its API calls; empty: its own origin.
    pub(crate) api_base: String,
    /// The preset for an empty database, inline JSON or a file's path.
    pub(crate) preset: Option<String>,
    /// The least severe event on stdout.
    pub(crate) log_level: LevelFilter,
    /// Events with their own level on stdout.
    pub(crate) log: Vec<(String, LevelFilter)>,
    /// Events with their own level in the `log` table.
    pub(crate) log_db: Vec<(String, LevelFilter)>,
}

/// Runs the server until Ctrl-C.
///
/// # Errors
///
/// When the database does not open or close, or the server does not start.
pub(crate) async fn serve(input: Serve) -> Result<(), AnyError> {
    let db = Db::open(input.db.clone()).await?;
    let served = run(&input, db.clone()).await;
    // However it ended: the subscriber holds a clone to the process's end.
    db.close().await?;
    served
}

/// The server on `db`, until Ctrl-C.
async fn run(input: &Serve, db: Db) -> Result<(), AnyError> {
    let face = ui::Settings::from_params(ui::SettingsParams {
        api_base: input.api_base.clone(),
    });

    // The one subscriber: stdout, and the `log` table and its live feed.
    let logs = usecase::logs::feed();
    tracing::subscriber::set_global_default(input.subscriber(&db, logs.clone())?)?;

    // The markets' newest candles, in memory: the market job adds to them,
    // the kept legs are valued by them, the markets route shows them.
    let candles = models::market_candle_1h::MarketCandles1hExchangeAssetMapCached::default();
    // Every `enabled` network, each over its stored nodes and built by its
    // chain; a node that cannot recover disabled in the database, every
    // node's calls counted there. A network that does not build, or whose
    // nodes do not answer, only fails its own jobs, with why.
    let container = Arc::new(Container::<usecase::Transport>::new(
        usecase::sdk::Stores::storage(db.clone(), candles.clone()),
    ));
    // Every chain this server runs; `POST /v1/networks` registers a new
    // network through the same.
    let chains = Arc::new(
        usecase::Chains::default()
            .with::<chain_bitcoin::Info, chain_bitcoin::Factory>()
            .with::<chain_bnb::Info, chain_bnb::Factory>()
            .with::<chain_ethereum::Info, chain_ethereum::Factory>()
            .with::<chain_solana::Info, chain_solana::Factory>()
            // Tron's HTTP API is REST: its own transport.
            .over::<chain_tron::Info, chain_tron::Factory>(|url, endpoint| {
                Ok(Arc::new(chain_tron::Rest::new(url, endpoint)?))
            }),
    );
    usecase::Networks::new(&mut *db.conn().await?, db.clone())
        .await?
        .register(&chains, &container);
    // Whether a user exists, once `--config` has seeded an empty database:
    // `/v1/version` says `missing_root` until one does.
    let root_exists = usecase::bootstrap::bootstrap(&db, input.preset.as_deref()).await?;
    let state = Arc::new(AppState {
        container,
        queue: usecase::tasks::queue(db.clone()),
        actions: Arc::new(usecase::workers::trigger::actions::registry()),
        db,
        logs,
        candles: candles.clone(),
        chains,
        root_exists: root_exists.into(),
        stream: httpio::sse::SseStream::default(),
    });

    let (container, db, queue, actions) =
        (&state.container, &state.db, &state.queue, &state.actions);
    // Each recurring worker seeds its own jobs when the queue starts: the index job per
    // network (queueing trigger rounds at the tip, whose sends become broadcast jobs),
    // one prune job and one market job.
    let jobs = Executor::new(queue.clone(), TICK)
        .add(workers::index::Index::new(
            container.clone(),
            db.clone(),
            queue.clone(),
        ))
        .add(workers::prune::Prune::new(db.clone(), container.clone()))
        .add(workers::broadcast::Broadcast::new(
            container.clone(),
            db.clone(),
        ))
        .add(workers::trigger::Round::new(
            container.clone(),
            db.clone(),
            queue.clone(),
            actions.clone(),
        ));
    // The market job: every 10 s, each market's quotes into its hourly
    // candles.
    let http = market::client()?;
    let jobs = jobs
        .add(workers::market::Candles::new(
            db.clone(),
            vec![
                Box::new(market::Binance::new(http.clone())),
                Box::new(market::Bitstamp::new(http.clone())),
                Box::new(market::Coinbase::new(http.clone())),
                Box::new(market::CoinGecko::new(http.clone())),
                Box::new(market::Kraken::new(http)),
            ],
            candles,
        ))
        .run();
    let networks = container.networks().len();
    let router = api::router(state).merge(face.routes()?);
    let listener = tokio::net::TcpListener::bind(input.bind).await?;
    let bind = input.bind.to_string();
    tracing::info!(target: events::APP_START, version = crate::config::VERSION, networks, bind);
    // Handlers in flight drain before `serve` returns; jobs left running
    // resume on the next start.
    let served = axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    jobs.stop().await;
    tracing::event!(target: events::APP_STOP, tracing::Level::INFO, {});
    Ok(served?)
}

impl Serve {
    /// The one subscriber, two layers, each with its own filter: every
    /// event at `log_level` (or its `log` level) as a line on stdout
    /// ([`Line`]); and every event from `debug` (or its `log_db` level),
    /// and every failed or broken `rpc.http.*`, to the `log` table of `db`
    /// and to `feed` ([`DbLayer`]).
    ///
    /// # Errors
    ///
    /// A level that does not parse.
    fn subscriber(&self, db: &Db, feed: Feed) -> Result<impl Subscriber + use<>, AnyError> {
        let stdout = self.stdout()?;
        let failed_http = filter_fn(|metadata| {
            [rpc::events::RPC_HTTP_FAILED, rpc::events::RPC_HTTP_BROKEN]
                .contains(&metadata.target())
        });
        // Our events are named (`rpc.http.failed`, `index.step`); a library's are
        // its module path (`hyper_util::client`): kept from warn only, so
        // its connection chatter never fills the table.
        let ours = filter_fn(|metadata| {
            metadata.is_span()
                || !metadata.target().contains("::")
                || *metadata.level() <= Level::WARN
        });
        let kept = filter(LevelFilter::DEBUG, &self.log_db)?
            .and(ours)
            .or(failed_http);
        let database = DbLayer::new(db.clone(), feed).with_filter(kept);
        Ok(tracing_subscriber::registry().with(stdout).with(database))
    }

    /// Every event at `log_level` (or its `log` level) as a line on
    /// stdout ([`Line`]).
    fn stdout<S: Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>>(
        &self,
    ) -> Result<impl Layer<S> + use<S>, AnyError> {
        Ok(tracing_subscriber::fmt::layer()
            .event_format(Line)
            .with_writer(std::io::stdout)
            .with_filter(filter(self.log_level, &self.log)?))
    }
}

/// An `EnvFilter` at `level`, each of `targets` at its own, every span
/// let through so each event keeps its context.
fn filter<S: Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>>(
    level: LevelFilter,
    targets: &[(String, LevelFilter)],
) -> Result<impl tracing_subscriber::layer::Filter<S> + use<S>, AnyError> {
    let mut directives = level.to_string();
    for (target, level) in targets {
        directives.push_str(&format!(",{target}={level}"));
    }
    let env = EnvFilter::builder().parse(directives)?;
    Ok(env.or(filter_fn(|metadata: &Metadata<'_>| metadata.is_span())))
}
