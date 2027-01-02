//! `TransactionIndexStore` on the `transaction_index` model. Giving one up
//! forgets its transaction ([`indexes::forget`]); the sends in flight
//! are the `transaction` model's pending rows.

use base::{
    Address, Confirmed, IndexState, IntoIndex, Network, Networked as _, TransactionIndex,
    TransactionIndexStore,
};

use super::{ServerStores, Stores};

use crate::models::{
    transaction::{self, Transaction, TransactionId},
    transaction_index::{self, Why},
};
use crate::usecase::indexes::transaction as indexes;

/// Index `index`'s id: its transaction's.
fn id(index: &TransactionIndex) -> error::Result<TransactionId> {
    Ok(TransactionId::new(index.network(), &index.transaction.id)?)
}

#[async_trait::async_trait]
impl TransactionIndexStore for ServerStores {
    async fn insert(&self, _index: &dyn IntoIndex<TransactionIndex>) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "transaction indexes must be inserted through an organization store"
        )
    }

    async fn find_all(&self, network: &Network) -> ::error::Result<Vec<TransactionIndex>> {
        dsql::with_conn(&self.db, async |c| {
            transaction_index::db::find_all_orgs(c, network).await
        })
        .await
    }

    async fn move_start(&self, index: &TransactionIndex, start: u64) -> ::error::Result<()> {
        let id = id(index)?;
        dsql::with_conn(&self.db, async |c| {
            transaction_index::db::move_start_all(c, &id, start).await
        })
        .await
    }

    async fn set_state(
        &self,
        index: &TransactionIndex,
        state: IndexState,
        reason: Option<&str>,
    ) -> ::error::Result<()> {
        let id = id(index)?;
        let at = index.progress.indexed_at.map(i64::try_from).transpose()?;
        dsql::with_conn(&self.db, async |c| {
            transaction_index::db::update_state_all(c, &id, at, state, reason).await
        })
        .await?;
        Ok(())
    }

    async fn settle(&self, index: &TransactionIndex, confirmed: &Confirmed) -> ::error::Result<()> {
        let id = id(index)?;
        let mut conn = self.db.conn().await?;
        dsql::begin(&mut conn, async |tx| {
            let orgs = transaction_index::db::find_orgs_by_id(tx, &id).await?;
            for org in orgs {
                if let Some(found) = confirmed.found {
                    transaction::db::update_mined(tx, &org, &id, found, confirmed.reverted).await?;
                }
                transaction_index::db::settle(tx, &org, &id, confirmed).await?;
            }
            Ok::<_, error::Error>(())
        })
        .await
    }

    async fn give_up(&self, index: &TransactionIndex) -> ::error::Result<()> {
        let id = id(index)?;
        let mut conn = self.db.conn().await?;
        dsql::begin(&mut conn, async |tx| {
            let orgs = transaction_index::db::find_orgs_by_id(tx, &id).await?;
            for org in orgs {
                indexes::forget(tx, &org, &[&id], Why::Jump).await?;
                transaction_index::db::give_up(tx, &org, &[&id], Why::Jump.as_str()).await?;
            }
            Ok::<_, error::Error>(())
        })
        .await
    }

    async fn delete(&self, _index: &TransactionIndex) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "transaction indexes must be deleted through an organization store"
        )
    }

    async fn find_sent(&self, _sender: &Address) -> ::error::Result<Vec<base::Transaction>> {
        Ok(Vec::new())
    }
}

#[async_trait::async_trait]
impl TransactionIndexStore for Stores {
    async fn insert(&self, _index: &dyn IntoIndex<TransactionIndex>) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "transaction indexes are inserted directly through transaction_index::db::insert"
        )
    }

    async fn find_all(&self, _network: &Network) -> ::error::Result<Vec<TransactionIndex>> {
        error::bail!(
            Internal,
            "transaction indexes are read only through the server container"
        )
    }

    async fn move_start(&self, _index: &TransactionIndex, _start: u64) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "transaction indexes are updated only through the server container"
        )
    }

    async fn set_state(
        &self,
        _index: &TransactionIndex,
        _state: IndexState,
        _reason: Option<&str>,
    ) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "transaction indexes are updated only through the server container"
        )
    }

    async fn settle(
        &self,
        _index: &TransactionIndex,
        _confirmed: &Confirmed,
    ) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "transaction indexes are settled only through the server container"
        )
    }

    async fn give_up(&self, _index: &TransactionIndex) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "transaction indexes are given up only through the server container"
        )
    }

    async fn delete(&self, _index: &TransactionIndex) -> ::error::Result<()> {
        error::bail!(
            Internal,
            "transaction indexes are deleted directly through transaction_index::db::delete"
        )
    }

    async fn find_sent(&self, sender: &Address) -> ::error::Result<Vec<base::Transaction>> {
        dsql::with_conn(&self.db, async |c| {
            transaction::db::find_sent_by(c, &self.org, sender).await
        })
        .await?
        .into_iter()
        .map(Transaction::transaction)
        .collect::<error::Result<_>>()
    }
}
