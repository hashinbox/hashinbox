//! A scripted quote source for the SQLite server suite.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use super::super::{Error, Market, NetworkAsset, quoted};
use crate::models::market::Quote;

/// A market quoting `price` for every asset, or failing when `None`;
/// counts its asks.
pub(crate) struct Fixed {
    pub(crate) name: &'static str,
    pub(crate) price: Option<&'static str>,
    pub(crate) interval: Duration,
    pub(crate) asked: Arc<AtomicUsize>,
}

impl Fixed {
    pub(crate) fn new(name: &'static str, price: Option<&'static str>) -> Self {
        Self {
            name,
            price,
            interval: Duration::ZERO,
            asked: Arc::default(),
        }
    }
}

#[async_trait::async_trait]
impl Market for Fixed {
    fn name(&self) -> &'static str {
        self.name
    }

    fn interval(&self) -> Duration {
        self.interval
    }

    async fn quotes(&self, assets: &[NetworkAsset]) -> Result<Vec<Quote>, Error> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let price: base::Decimal = self
            .price
            .ok_or_else(|| Error::unavailable("HTTP 451"))?
            .parse()?;
        let prices = assets
            .iter()
            .map(|asset| (asset.ticker.clone(), price.clone()));
        Ok(quoted(self.name, prices.collect()))
    }
}
