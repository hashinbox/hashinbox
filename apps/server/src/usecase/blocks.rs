//! Kept blocks over the `block`, `wallet_index`, `transaction_index`,
//! `transaction` and `leg` models, its legs valued by the `network_asset`
//! model and the market candles in memory: each model writes its own
//! table, the order lives here.

use std::collections::{BTreeMap, BTreeSet};

use base::{Block as BaseBlock, Network};
use dsql::Conn;

use crate::models::{
    Block, NetworkAsset, block, leg, market_candle_1h::MarketCandles1hExchangeAssetMapCached,
    network_asset, organization::OrgId, transaction, transaction_index, wallet_index,
};

/// One organization's kept facts from a shared server block ([`Kept`]).
pub(crate) struct OrgKept {
    /// Legs kept for this organization, each with its index's running total.
    pub(crate) legs: leg::Legs,
    /// Watched transactions found in this block for this organization.
    pub(crate) found: Vec<(String, bool)>,
}

/// One shared block as [`keep`] kept and fanned out across organizations.
pub(crate) struct Kept {
    /// Its position.
    pub(crate) position: i64,
    /// Its transactions, as fetched.
    pub(crate) transactions: usize,
    /// Total matched transactions across all affected organizations.
    pub(crate) matched: usize,
    /// Total legs kept across all affected organizations.
    pub(crate) legs: usize,
    /// Per-organization kept facts, in deterministic `OrgId` order.
    pub(crate) per_org: BTreeMap<OrgId, OrgKept>,
}

/// Keeps `run` (one network, linked) once and demuxes matching facts into
/// every affected organization in one SQL transaction. Organizations are
/// processed in deterministic ascending `OrgId` order to avoid AB-BA lock
/// inversion deadlocks.
///
/// # Errors
///
/// When a block does not decode or a write fails; in one transaction, so
/// nothing is kept then.
pub(crate) async fn keep(
    conn: &mut Conn,
    run: &[BaseBlock],
    candles: &MarketCandles1hExchangeAssetMapCached,
) -> error::Result<Vec<Kept>> {
    let Some(first) = run.first() else {
        return Ok(Vec::new());
    };
    let chain = first.network.chain.as_str().to_owned();
    let network = first.network.name.clone();
    dsql::begin(conn, async |tx| {
        let assets = network_asset::db::find_of_network(tx, &chain, &network).await?;
        let mut kept = Vec::with_capacity(run.len());
        for base in run {
            let mut block = Block::try_from(base)?;
            block::db::insert(tx, &mut block).await?;
            kept.push(apply(tx, block, &assets, candles).await?);
        }
        Ok(kept)
    })
    .await
}

/// Applies one kept `block` across every organization whose wallet or
/// transaction indexes advance onto it, in 072's write order.
async fn apply(
    conn: &mut Conn,
    block: Block,
    assets: &[NetworkAsset],
    candles: &MarketCandles1hExchangeAssetMapCached,
) -> error::Result<Kept> {
    let transactions = block.transactions.len();
    let ours_by_org = wallet_index::db::advance_all(conn, &block).await?;
    transaction_index::db::update_indexed_at_all(conn, &block).await?;
    let watched_by_org =
        transaction_index::db::update_found_at_all(conn, &block, &block.txids()).await?;
    let affected: BTreeSet<OrgId> = ours_by_org
        .keys()
        .chain(watched_by_org.keys())
        .cloned()
        .collect();
    let empty = BTreeSet::new();
    let mut per_org = BTreeMap::new();
    let mut total_matched = 0;
    let mut total_legs = 0;
    for org in affected {
        let ours = ours_by_org.get(&org).unwrap_or(&empty);
        let watched = watched_by_org.get(&org).unwrap_or(&empty);
        // Fast path: skip cloning and DB writes when this org has no watched
        // transaction and no leg/reward touching any of its advanced indexes.
        let touches = !watched.is_empty()
            || block.transactions.iter().any(|tx| {
                tx.legs
                    .iter()
                    .any(|leg| ours.contains(leg.wallet_index_id.as_ref()))
            })
            || block
                .rewards
                .iter()
                .any(|reward| ours.contains(reward.wallet_index_id.as_ref()));
        if !touches {
            continue;
        }
        let mut org_block = block.clone();
        let behind = if watched.is_empty() {
            BTreeSet::new()
        } else {
            let senders = org_block.indexes_of(watched);
            wallet_index::db::find_behind_block(conn, &org, &org_block, &senders).await?
        };
        org_block.keep(ours, watched, &behind);
        let found: Vec<(String, bool)> = org_block
            .transactions
            .iter()
            .filter(|transaction| watched.contains(transaction.id.as_ref()))
            .map(|transaction| (transaction.txid.clone(), transaction.state == 2))
            .collect();
        let matched = org_block.transactions.len();
        let mut legs = org_block.take_legs();
        if !legs.is_empty() {
            leg::db::delete_in(
                conn,
                &org,
                &org_block.id,
                org_block.position,
                &legs.indexes(),
            )
            .await?;
        }
        for transaction in &org_block.transactions {
            transaction::db::upsert(conn, &org, transaction).await?;
            leg::db::delete_moved(conn, &org, &org_block.id, &transaction.id).await?;
        }
        if !legs.is_empty() {
            legs.price(assets, candles)?;
            leg::db::append(conn, &org, &mut legs, org_block.position).await?;
        }
        if matched > 0 || !legs.is_empty() || !found.is_empty() {
            total_matched += matched;
            total_legs += legs.len();
            per_org.insert(org, OrgKept { legs, found });
        }
    }
    Ok(Kept {
        position: block.position,
        transactions,
        matched: total_matched,
        legs: total_legs,
        per_org,
    })
}

/// Deletes blocks of `network` from position `from` up across all
/// organizations (a reorg, design 088): rows first so a block holds only its
/// rewards once it goes: others' transactions gone with their legs,
/// adjustments gone, then our sends (`broadcasted_at`) and their legs back to
/// pending (retaining funds reservations), the shared block rows deleted, and
/// every organization's indexes capped below `from`. In one transaction: all
/// or none.
///
/// # Errors
///
/// When a write fails.
pub(crate) async fn delete_from(
    conn: &mut Conn,
    network: &Network,
    from: i64,
) -> error::Result<()> {
    let to = from - 1;
    dsql::begin(conn, async |tx| {
        // Lock index rows before transaction/leg/block rows to match
        // `blocks::keep` and `wallets::reconcile` (avoiding AB-BA deadlocks).
        wallet_index::db::cap_indexed_at_all(tx, network, to).await?;
        transaction_index::db::cap_indexed_at_all(tx, network, to).await?;
        transaction_index::db::update_unfound_from_all(tx, network, from).await?;
        transaction::db::delete_unbroadcast_from_all(tx, network, from).await?;
        leg::db::delete_adjustments_from_all(tx, network, from).await?;
        leg::db::update_pending_from_all(tx, network, from).await?;
        transaction::db::update_pending_from_all(tx, network, from).await?;
        block::db::delete_from(tx, network, from).await?;
        Ok(())
    })
    .await
}
