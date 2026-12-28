//! `/api/markets`: the market data sources, with each asset's latest USD
//! price from memory; turning one's feed on or off; and one market's
//! hourly candles of an asset over the last 7 days.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
};
use serde::{Deserialize, Serialize};
use utoipa::IntoParams;
use utoipa_axum::routes;

use crate::models::Session;

use crate::{
    api::{
        AppState,
        group::{Router, session},
    },
    events,
    models::{
        market,
        market_candle_1h::{self, MarketCandle1h},
        market_quote::{self, MarketQuote},
    },
    usecase::now,
};
use error::{Error, ResultExt as _, ensure};

/// How far back candles are read, Unix seconds.
const WEEK_S: i64 = 7 * 24 * 60 * 60;

pub(super) fn routes(r: &mut Router) {
    r.group([session], |r| {
        r.routes(routes!(list));
        r.routes(routes!(set_feed));
        r.routes(routes!(list_candles));
    });
}

/// `GET /api/markets`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = MarketList)]
struct ListResponse {
    /// Every market, by name.
    markets: Vec<MarketQuote>,
    /// Each asset's latest USD price, exact decimal, by ticker: the median
    /// close of the markets' candles of the current hour; empty until the
    /// market job's first tick after a start.
    prices: BTreeMap<String, String>,
}

#[utoipa::path(
    get,
    path = "/api/markets",
    operation_id = "markets_list",
    summary = "List the markets and the latest prices",
    description = "Every market data source: its name, whether it is asked for quotes \
        (`feed`), when it was last changed and when its last quote answered (`last_at`); \
        and, by ticker, each asset's latest USD price: the median close of the current \
        hour's candles. Any session may read it.",
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The markets", body = ListResponse),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "markets"
)]
async fn list(
    _session: Session,
    State(state): State<Arc<AppState>>,
) -> Result<Json<ListResponse>, Error> {
    // Every market, by name, each with its last quote.
    let markets = dsql::with_conn(&state.db, market_quote::db::find_all).await?;
    let prices = state.candles.prices().into_iter();
    Ok(Json(ListResponse {
        markets,
        prices: prices
            .map(|(ticker, usd)| (ticker, usd.to_string()))
            .collect(),
    }))
}

/// The market a route acts on.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Path)]
struct MarketPath {
    /// Its name, as `GET /api/markets` lists it.
    name: String,
}

/// `PATCH /api/markets/{name}` body.
#[derive(Clone, Deserialize, utoipa::ToSchema)]
#[schema(as = SetMarketRequest)]
#[serde(deny_unknown_fields)]
struct SetRequest {
    /// Whether it is asked for quotes.
    feed: bool,
}

#[scope::utoipa(
    patch,
    path = "/api/markets/{name}",
    operation_id = "market_update",
    summary = "Turn a market's feed on or off",
    description = "Stores whether the market is asked for quotes; the market job reads it \
        on its next tick (within 10 s).",
    params(MarketPath),
    request_body = SetRequest,
    responses(
        (status = 200, description = "Stored", body = MarketQuote),
        (status = 400, description = "Malformed body", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 403, description = "Missing scope", body = Error),
        (status = 404, description = "No such market", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "markets"
)]
async fn set_feed(
    session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<MarketPath>,
    request: Result<Json<SetRequest>, JsonRejection>,
) -> Result<Json<MarketQuote>, Error> {
    scope::require!(session, "com.hashinbox.markets");
    let Json(request) = request?;
    let name = path.name.as_str();
    let feed = request.feed;
    let quoted = dsql::with_conn(&state.db, async |c| {
        dsql::begin(c, async |tx| {
            let changed = market::db::update_feed(tx, name, feed, now()).await?;
            ensure!(changed > 0, NotFound, "no such market");
            Ok::<_, Error>(market_quote::db::get(tx, name).await?)
        })
        .await
    })
    .await?;
    tracing::info!(target: events::MARKET_FEED_SET, market = name, feed);
    Ok(Json(quoted))
}

/// Which candles `GET /api/markets/{name}/candles` reads.
#[derive(Clone, Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct CandlesQuery {
    /// The asset's ticker (`BTC`).
    asset: String,
    /// Only the hours starting at or after this, Unix seconds; at most the
    /// last 7 days.
    after: Option<i64>,
}

/// `GET /api/markets/{name}/candles`.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[schema(as = MarketCandles)]
struct CandlesResponse {
    /// The market's hourly candles of the asset, oldest first.
    candles: Vec<MarketCandle1h>,
}

#[utoipa::path(
    get,
    path = "/api/markets/{name}/candles",
    operation_id = "market_candles_list",
    summary = "List a market's hourly candles of an asset",
    description = "The market's own hourly USD candles of the asset (open, high, low and \
        close of its quotes) from `after` on, at most the last 7 days, oldest first; the \
        current hour's moves until the hour ends. Any session may read them.",
    params(MarketPath, CandlesQuery),
    security(("bearer" = [])),
    responses(
        (status = 200, description = "The candles", body = CandlesResponse),
        (status = 400, description = "Malformed query", body = Error),
        (status = 401, description = "Missing or invalid bearer token", body = Error),
        (status = 404, description = "No such market", body = Error),
        (status = 503, description = "The store is unavailable", body = Error)
    ),
    tag = "markets"
)]
async fn list_candles(
    _session: Session,
    State(state): State<Arc<AppState>>,
    Path(path): Path<MarketPath>,
    query: Result<Query<CandlesQuery>, QueryRejection>,
) -> Result<Json<CandlesResponse>, Error> {
    let Query(query) = query?;
    let (name, asset) = (path.name.as_str(), query.asset.as_str());
    let from = query.after.unwrap_or(0).max(now() / 1000 - WEEK_S);
    let candles = dsql::with_conn(&state.db, async |c| {
        dsql::read(c, async |tx| {
            if market::db::get(tx, name).await.optional()?.is_none() {
                return Ok::<_, Error>(None);
            }
            Ok(Some(
                market_candle_1h::db::find_of_market(tx, name, asset, from).await?,
            ))
        })
        .await
    })
    .await?;
    let candles = candles.ok_or_else(|| Error::not_found("no such market"))?;
    Ok(Json(CandlesResponse {
        candles: candles.into_iter().collect(),
    }))
}
