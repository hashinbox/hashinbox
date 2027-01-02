//! `base::InputStore` on the `leg` model: unspent coins of addresses.

use std::collections::BTreeMap;

use base::{Address, InputStore, Inputs, Network};

use super::Stores;
use crate::models::leg;

/// Placeholder [`InputStore`] for the server RX container, which never builds
/// transactions.
pub(super) struct NoInputs;

#[async_trait::async_trait]
impl InputStore for NoInputs {
    async fn find_unspent(&self, _addresses: &[Address]) -> ::error::Result<Inputs> {
        Ok(Inputs::default())
    }
}

#[async_trait::async_trait]
impl InputStore for Stores {
    async fn find_unspent(&self, addresses: &[Address]) -> ::error::Result<Inputs> {
        let mut by_network: BTreeMap<Network, Vec<String>> = BTreeMap::new();
        for address in addresses {
            by_network
                .entry(address.network.clone())
                .or_default()
                .push(address.value.clone());
        }
        let mut conn = self.db.conn().await?;
        dsql::read(&mut conn, async |tx| {
            let mut inputs = Vec::new();
            for (network, values) in &by_network {
                let values: Vec<&str> = values.iter().map(String::as_str).collect();
                inputs.extend(leg::db::find_unspent(tx, &self.org, network, &values).await?);
            }
            Ok(Inputs::from(inputs))
        })
        .await
    }
}
