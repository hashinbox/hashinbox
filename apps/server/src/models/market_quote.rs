//! A market with when its last quote answered: a `market` row and its
//! newest candle (`market_candle_1h`), read in one query.

use diesel::Queryable;
use serde::Serialize;

/// A market and when its last quote answered.
#[derive(Clone, Debug, PartialEq, Eq, Queryable, Serialize, utoipa::ToSchema)]
#[schema(as = MarketListing)]
pub(crate) struct MarketQuote {
    /// Its implementation: `binance`, `kraken`, `coinbase`, `bitstamp` or
    /// `coingecko`.
    pub(crate) name: String,
    /// Whether it is asked for quotes.
    pub(crate) feed: bool,
    /// Unix ms it was last changed.
    pub(crate) updated_at: i64,
    /// When its last quote answered, Unix ms; always present, null: no
    /// candle kept.
    #[schema(required)]
    pub(crate) last_at: Option<i64>,
}

impl MarketQuote {
    /// Creates a new MarketQuote instance.
    pub(crate) fn new(name: String, feed: bool, updated_at: i64, last_at: Option<i64>) -> Self {
        Self { name, feed, updated_at, last_at }
    }
}

/// The quote statements.
pub(crate) mod db {
    use diesel::{
        QueryResult,
        dsl::max,
        sql_types::{BigInt, Bool, Nullable, Text},
    };
    use dsql::{Backend, Conn, prelude::*};

    use super::MarketQuote;
    use crate::models::schema::{market, market_candle_1h};

    /// Builds the select query.
    fn build_select() -> market::BoxedQuery<'static, Backend, (Text, Bool, BigInt, Nullable<BigInt>)> {
        select()
    }

    /// A market's columns and its newest candle's `updated_at`.
    fn select() -> market::BoxedQuery<'static, Backend, (Text, Bool, BigInt, Nullable<BigInt>)> {
        let last_at = market_candle_1h::table
            .filter(market_candle_1h::market.eq(market::name))
            .select(max(market_candle_1h::updated_at))
            .single_value();
        market::table
            .select((market::name, market::feed, market::updated_at, last_at))
            .into_boxed()
    }

    /// Every market, by name.
    pub(crate) async fn find_all(conn: &mut Conn) -> QueryResult<Vec<MarketQuote>> {
        build_select().order(market::name).load(conn).await
    }

    /// Market `name`; not found unless kept.
    pub(crate) async fn get(conn: &mut Conn, name: &str) -> QueryResult<MarketQuote> {
        select()
            .filter(market::name.eq(name.to_owned()))
            .get_result(conn)
            .await
    }
}
