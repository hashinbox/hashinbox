//! `base`'s store traits (`BlockStore`, `WalletIndexStore`,
//! `TransactionIndexStore`, `InputStore`, `Holdings`) on the models, one file
//! per trait: [`ServerStores`] serves the shared RX indexer across all
//! organizations; [`Stores`] serves one organization's TX/wallet reads. A
//! store only orchestrates; every statement is a model's.

mod blocks;
mod holdings;
mod indexes;
mod inputs;
pub(crate) mod transaction_indexes;

use std::sync::Arc;

use blocks::NoBlocks;
use inputs::NoInputs;

use crate::{
    db::Db,
    models::{market_candle_1h::MarketCandles1hExchangeAssetMapCached, organization::OrgId},
};

/// Every `base` RX store of the server's shared indexer across all
/// organizations: inserts each block once and demuxes matching
/// wallet/transaction facts, settles, jumps, skips, and reorgs across every
/// affected organization.
#[derive(Clone)]
pub(crate) struct ServerStores {
    db: Db,
    candles: MarketCandles1hExchangeAssetMapCached,
}

impl ServerStores {
    /// Server stores on `db`, valuing kept legs by `candles`.
    pub(crate) const fn new(db: Db, candles: MarketCandles1hExchangeAssetMapCached) -> Self {
        Self { db, candles }
    }

    /// Server stores packaged as `base::Storage` for the server RX container.
    pub(crate) fn storage(db: Db, candles: MarketCandles1hExchangeAssetMapCached) -> base::Storage {
        let stores = Arc::new(Self::new(db, candles));
        base::Storage {
            blocks: stores.clone(),
            indexes: stores.clone(),
            transaction_indexes: stores,
            inputs: Arc::new(NoInputs),
            holdings: Arc::new(base::NoHoldings),
        }
    }
}

/// Every `base` TX/wallet store of one organization over the shared database:
/// its unspent inputs, recipient holdings, and in-flight sends (Ethereum
/// nonces). Never runs an indexer. Clones share the pool.
#[derive(Clone)]
pub(crate) struct Stores {
    db: Db,
    org: OrgId,
}

impl Stores {
    /// Every TX store of `org` on `db`.
    pub(crate) const fn new(db: Db, org: OrgId) -> Self {
        Self { db, org }
    }

    /// Its pool (tests).
    #[cfg(test)]
    pub(crate) const fn db(&self) -> &Db {
        &self.db
    }

    /// Whose rows it reads and writes (tests).
    #[cfg(test)]
    pub(crate) const fn org(&self) -> &OrgId {
        &self.org
    }

    /// Every TX store of `org` on `db`, as an organization's services take them.
    pub(crate) fn storage(db: Db, org: OrgId) -> base::Storage {
        let stores = Arc::new(Self::new(db, org));
        base::Storage {
            blocks: Arc::new(NoBlocks),
            indexes: stores.clone(),
            transaction_indexes: stores.clone(),
            inputs: stores.clone(),
            holdings: stores,
        }
    }
}
