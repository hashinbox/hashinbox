//! Each network's indexing progress and observed finality in `network_index`.

use serde::Serialize;

/// One network's observed tip and finality, with indexing counters across restarts.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq, utoipa::ToSchema)]
pub(crate) struct NetworkIndex {
    /// The node's newest block at the indexer's last read.
    pub(crate) tip: u64,
    /// The chain's final position, written with `tip`.
    pub(crate) confirmed: u64,
    #[serde(skip)]
    pub(crate) reported: bool,
    /// The last kept block; always present, null: none yet.
    #[schema(required)]
    pub(crate) indexed: Option<u64>,
    /// Unix ms of the indexer's last read whose tip moved; always present.
    #[schema(required)]
    pub(crate) checked_at: Option<u64>,
    /// Blocks kept.
    pub(crate) blocks: u64,
    /// Kept blocks reorged because the chain took them back.
    pub(crate) reorgs: u64,
    /// Failed steps; why the last failed is the index job's `reason`.
    pub(crate) failures: u64,
}

impl NetworkIndex {
    /// One indexer step, what [`db::upsert`] writes: the tip as `after` has
    /// it, `confirmed` as the chain's final position,
    /// `checked_at` `now`, and each counter what it grew by since `before`
    /// (the stats last saved). `None` while no tip is known: nothing to
    /// write, or while finality is unknown.
    pub(crate) fn step(before: &base::Stats, after: &base::Stats, now: u64) -> Option<Self> {
        let (tip, confirmed) = (after.tip?, after.confirmed?);
        Some(Self {
            tip,
            confirmed,
            reported: after.reported,
            indexed: after.last.as_ref().map(|last| last.position),
            checked_at: Some(now),
            blocks: after.blocks.saturating_sub(before.blocks),
            reorgs: after.reorgs.saturating_sub(before.reorgs),
            failures: after.failures.saturating_sub(before.failures),
        })
    }
}

/// The `network_index` table's statements.
pub(crate) mod db {
    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use diesel::{
        prelude::*,
        sql_types::{BigInt, Bool, Nullable},
    };
    use dsql::{Conn, prelude::RunQueryDsl};

    use crate::models::{int, schema::network_index};

    /// Writes one step ([`NetworkIndex::step`]) to `network`'s row, the row
    /// made by the first. `tip` and `confirmed` only move forward, unless the
    /// step reorged blocks (a reorg, which may shorten the chain): a step read
    /// from a node behind the last one (a failover) keeps them. `indexed` takes
    /// a known position. `checked_at` moves only when the tip does (a node
    /// that stopped producing does not look fresh), and the counters add up.
    /// The first node report can correct an estimate in either direction.
    ///
    /// # Errors
    ///
    /// When a value is out of range or the write fails.
    pub(crate) async fn upsert(
        conn: &mut Conn,
        network: &base::Network,
        step: &NetworkIndex,
    ) -> error::Result<()> {
        use diesel::dsl::case_when;
        use network_index::{
            blocks, checked_at, confirmed, failures, indexed, reorgs, reported, tip,
        };

        let position = |value: Option<u64>| value.map(int).transpose();
        let new_tip = int(step.tip)?;
        let new_confirmed = int(step.confirmed)?;
        let new_report = step.reported.into_sql::<Bool>();
        let (new_indexed, new_checked_at) = (position(step.indexed)?, position(step.checked_at)?);
        let (new_blocks, new_reorgs, new_failures) =
            (int(step.blocks)?, int(step.reorgs)?, int(step.failures)?);
        let reorged = || (new_reorgs > 0).into_sql::<Bool>();
        // Reports supersede estimates. Only estimates can roll back on a reorg.
        let rollback = (new_reorgs > 0 && !step.reported).into_sql::<Bool>();
        let advance = case_when(reported.ne(step.reported), new_report)
            .otherwise(confirmed.lt(new_confirmed).or(rollback));
        let known = new_indexed.into_sql::<Nullable<BigInt>>();
        diesel::insert_into(network_index::table)
            .values((
                network_index::chain.eq(network.chain.as_str()),
                network_index::network.eq(&network.name),
                tip.eq(new_tip),
                confirmed.eq(new_confirmed),
                reported.eq(step.reported),
                indexed.eq(new_indexed),
                checked_at.eq(new_checked_at),
                blocks.eq(new_blocks),
                reorgs.eq(new_reorgs),
                failures.eq(new_failures),
            ))
            .on_conflict((network_index::chain, network_index::network))
            .do_update()
            .set(
                (
                    checked_at.eq(case_when(
                        tip.lt(new_tip).or(reorged().and(tip.ne(new_tip))),
                        new_checked_at.into_sql::<Nullable<BigInt>>(),
                    )
                    .otherwise(checked_at)),
                    tip.eq(
                        case_when(tip.lt(new_tip).or(reorged()), new_tip.into_sql::<BigInt>())
                            .otherwise(tip),
                    ),
                    confirmed
                        .eq(case_when(advance, new_confirmed.into_sql::<BigInt>())
                            .otherwise(confirmed)),
                    reported.eq(reported.or(step.reported.into_sql::<Bool>())),
                    indexed.eq(case_when(known.is_not_null(), known).otherwise(indexed)),
                    blocks.eq(blocks + new_blocks),
                    reorgs.eq(reorgs + new_reorgs),
                    failures.eq(failures + new_failures),
                ),
            )
            .execute(conn)
            .await?;
        Ok(())
    }

    /// `network`'s confirmed position; not found while unknown (no row: no
    /// tip yet).
    pub(crate) async fn get_confirmed(
        conn: &mut Conn,
        network: &base::Network,
    ) -> QueryResult<i64> {
        network_index::table
            .filter(network_index::chain.eq(network.chain.as_str()))
            .filter(network_index::network.eq(&network.name))
            .select(network_index::confirmed)
            .first::<i64>(conn)
            .await
    }
}
