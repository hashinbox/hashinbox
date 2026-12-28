//! The `trigger` package's [`Store`] over the database: one organization's wallet
//! indexes of a network at its confirmed block, each read on a connection
//! borrowed for it alone, every statement `wallet_index`'s. Reads at a fixed
//! `confirmed` agree without one snapshot.

use ::trigger::{
    Store,
    selection::{Index, Selector},
};
use base::{Address, Asset, Network};

use crate::{
    db::Db,
    models::{organization::OrgId, wallet_index},
};

/// [`Store`] of the wallets of `org` on `network` at its confirmed position,
/// over the pool: what a round of that organization's triggers reads.
pub(crate) struct SqlStore {
    db: Db,
    org: OrgId,
    network: Network,
    confirmed: i64,
}

impl SqlStore {
    /// The indexes of `org`'s wallets on `network` over `db`, read at
    /// `confirmed`.
    pub(crate) const fn new(db: Db, org: OrgId, network: Network, confirmed: i64) -> Self {
        Self {
            db,
            org,
            network,
            confirmed,
        }
    }
}

#[async_trait::async_trait]
impl Store for SqlStore {
    async fn select(&mut self, selector: &Selector) -> ::error::Result<Vec<Index>> {
        let (org, network, confirmed) = (&self.org, &self.network, self.confirmed);
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::find_selected(c, org, network, selector, confirmed).await
        })
        .await
    }

    async fn find(&mut self, wanted: &[(Address, Asset)]) -> ::error::Result<Vec<Index>> {
        let (org, network, confirmed) = (&self.org, &self.network, self.confirmed);
        dsql::with_conn(&self.db, async |c| {
            wallet_index::db::find(c, org, network, wanted, confirmed).await
        })
        .await
    }
}
