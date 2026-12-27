//! `base::Holdings` on the `wallet_index` model: what the index knows of
//! who holds what, for pricing fees by recipient.

use std::collections::BTreeSet;

use base::{Address, Asset, Holdings, Spends};

use super::Stores;
use crate::models::wallet_index;

#[async_trait::async_trait]
impl Holdings for Stores {
    async fn holds(&self, spends: &Spends) -> ::error::Result<Vec<bool>> {
        let wanted = spends.recipients();
        let held: BTreeSet<(Address, Asset)> = dsql::with_conn(&self.db, async |c| {
            wallet_index::db::find_held(c, &self.org, wanted).await
        })
        .await?
        .into_iter()
        .collect();
        Ok(spends
            .iter()
            .map(|spend| {
                spend
                    .to
                    .as_ref()
                    .is_some_and(|to| held.contains(&(to.clone(), spend.asset.clone())))
            })
            .collect())
    }
}
