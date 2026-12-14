//! What each network's indexer last wrote: the `network_index` table. The
//! server indexes exactly the networks that have a row.

use serde::Serialize;

/// One network's indexing as its indexer last wrote it; the counters since
/// the row was made, across restarts. Written the first time the tip is
/// known: no row, no tip yet.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq, utoipa::ToSchema)]
pub(crate) struct NetworkIndex {
    /// The node's newest block at the indexer's last read.
    pub(crate) tip: u64,
    /// The chain's final position, written with `tip`.
    pub(crate) confirmed: u64,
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
    /// Fallback confirmations to recognize a legacy value on the first
    /// snapshot; `None` after the process has already saved one.
    #[serde(skip)]
    pub(crate) legacy_confirmations: Option<u64>,
}

impl NetworkIndex {
    /// One indexer step, what [`db::upsert`] writes: the tip as `after` has
    /// it, `confirmed` as the chain's final position,
    /// `checked_at` `now`, and each counter what it grew by since `before`
    /// (the stats last saved). `None` while no tip is known: nothing to
    /// write, or while finality is unknown.
    pub(crate) fn step(
        before: &base::Stats,
        after: &base::Stats,
        confirmations: u64,
        now: u64,
    ) -> Option<Self> {
        let (tip, confirmed) = (after.tip?, after.confirmed?);
        Some(Self {
            tip,
            confirmed,
            indexed: after.last.as_ref().map(|last| last.position),
            checked_at: Some(now),
            blocks: after.blocks.saturating_sub(before.blocks),
            reorgs: after.reorgs.saturating_sub(before.reorgs),
            failures: after.failures.saturating_sub(before.failures),
            legacy_confirmations: before.tip.is_none().then_some(confirmations),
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
    /// step reorged blocks (a reorg, which may shorten the chain), or the first
    /// snapshot replaces a value written with the old confirmations rule: a
    /// step read from a node behind the last one (a failover) keeps them.
    /// `indexed` takes a known position. `checked_at` moves only when the tip
    /// does (a node that stopped producing does not look fresh), and the
    /// counters add up.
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
        use network_index::{blocks, checked_at, confirmed, failures, indexed, reorgs, tip};

        let position = |value: Option<u64>| value.map(int).transpose();
        let (new_tip, new_confirmed) = (int(step.tip)?, int(step.confirmed)?);
        let (new_indexed, new_checked_at) = (position(step.indexed)?, position(step.checked_at)?);
        let (new_blocks, new_reorgs, new_failures) =
            (int(step.blocks)?, int(step.reorgs)?, int(step.failures)?);
        let reorged = || (new_reorgs > 0).into_sql::<Bool>();
        let known = new_indexed.into_sql::<Nullable<BigInt>>();
        let reset_confirmed = if let Some(confirmations) = step.legacy_confirmations {
            let confirmations = int(confirmations)?;
            network_index::table
                .filter(network_index::chain.eq(network.chain.as_str()))
                .filter(network_index::network.eq(&network.name))
                .select((tip, confirmed))
                .first::<(i64, i64)>(conn)
                .await
                .optional()?
                .is_some_and(|(old_tip, old_confirmed)| {
                    old_confirmed == old_tip.saturating_sub(confirmations).max(0)
                })
        } else {
            false
        };
        macro_rules! save {
            ($confirmed_value:expr) => {
                diesel::insert_into(network_index::table)
                    .values((
                        network_index::chain.eq(network.chain.as_str()),
                        network_index::network.eq(&network.name),
                        tip.eq(new_tip),
                        confirmed.eq(new_confirmed),
                        indexed.eq(new_indexed),
                        checked_at.eq(new_checked_at),
                        blocks.eq(new_blocks),
                        reorgs.eq(new_reorgs),
                        failures.eq(new_failures),
                    ))
                    .on_conflict((network_index::chain, network_index::network))
                    .do_update()
                    .set((
                        checked_at.eq(case_when(
                            tip.lt(new_tip).or(reorged().and(tip.ne(new_tip))),
                            new_checked_at.into_sql::<Nullable<BigInt>>(),
                        )
                        .otherwise(checked_at)),
                        tip.eq(case_when(
                            tip.lt(new_tip).or(reorged()),
                            new_tip.into_sql::<BigInt>(),
                        )
                        .otherwise(tip)),
                        confirmed.eq($confirmed_value),
                        indexed.eq(case_when(known.is_not_null(), known).otherwise(indexed)),
                        blocks.eq(blocks + new_blocks),
                        reorgs.eq(reorgs + new_reorgs),
                        failures.eq(failures + new_failures),
                    ))
                    .execute(conn)
                    .await?;
            };
        }
        if reset_confirmed {
            save!(new_confirmed.into_sql::<BigInt>());
        } else {
            save!(
                case_when(
                    confirmed.lt(new_confirmed).or(reorged()),
                    new_confirmed.into_sql::<BigInt>(),
                )
                .otherwise(confirmed)
            );
        }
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
