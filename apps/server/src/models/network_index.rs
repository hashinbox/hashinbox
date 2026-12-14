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
    pub(crate) finality_source: base::FinalitySource,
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
            finality_source: after.finality_source,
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

    use crate::models::{
        int,
        schema::{network_index, network_reported_finality},
    };

    /// A first report supersedes estimates, even a higher one from before a
    /// restart. Later reports only advance unless the index observed a reorg.
    async fn reported(
        conn: &mut Conn,
        network: &base::Network,
        source: base::FinalitySource,
        reorg_tip: Option<u64>,
    ) -> error::Result<Option<i64>> {
        use base::FinalitySource;
        use diesel::dsl::case_when;
        use network_reported_finality::{chain, position, table};

        let key = (network.chain.as_str(), network.name.as_str());
        match source {
            FinalitySource::Depth => return Ok(None),
            FinalitySource::Unreported => {
                if let Some(tip) = reorg_tip {
                    // A reorg above the last report does not invalidate that report.
                    diesel::delete(table.find(key).filter(position.gt(int(tip)?)))
                        .execute(conn)
                        .await?;
                }
            }
            FinalitySource::Reported(raw) => {
                let height = int(raw)?;
                diesel::insert_into(table)
                    .values((
                        chain.eq(key.0),
                        network_reported_finality::network.eq(key.1),
                        position.eq(height),
                    ))
                    .on_conflict((chain, network_reported_finality::network))
                    .do_update()
                    .set(
                        position.eq(case_when(
                            position
                                .lt(height)
                                .or(reorg_tip.is_some().into_sql::<Bool>()),
                            height.into_sql::<BigInt>(),
                        )
                        .otherwise(position)),
                    )
                    .execute(conn)
                    .await?;
            }
        }
        Ok(last_report(conn, network).await?)
    }

    async fn last_report(conn: &mut Conn, network: &base::Network) -> QueryResult<Option<i64>> {
        use network_reported_finality::{position, table};
        table
            .find((network.chain.as_str(), network.name.as_str()))
            .select(position)
            .first(conn)
            .await
            .optional()
    }

    /// Resolves a finalized-tag read for every EVM caller, including before the
    /// first indexing step. Only an index step publishes its tip and progress.
    pub(crate) async fn observe(
        conn: &mut Conn,
        network: &base::Network,
        report: Option<u64>,
    ) -> error::Result<Option<u64>> {
        let last = last_report(conn, network)
            .await?
            .map(dsql::uint)
            .transpose()?;
        let Some(height) = report.filter(|height| last.is_none_or(|last| *height > last)) else {
            return Ok(last);
        };
        dsql::begin(conn, async |tx| {
            let last = reported(tx, network, base::FinalitySource::Reported(height), None).await?;
            if let Some(last) = last {
                publish_report(tx, network, last).await?;
            }
            last.map(dsql::uint).transpose()
        })
        .await
    }

    /// Publishes a report only through the last index step's tip. Before that
    /// first step there is no progress row; the report is still durable.
    async fn publish_report(
        conn: &mut Conn,
        network: &base::Network,
        height: i64,
    ) -> QueryResult<()> {
        use diesel::dsl::case_when;
        use network_index::{confirmed, tip};
        let row = network_index::table.find((network.chain.as_str(), network.name.as_str()));
        let through = case_when(tip.lt(height), tip).otherwise(height.into_sql::<BigInt>());
        diesel::update(row)
            .set(confirmed.eq(through))
            .execute(conn)
            .await?;
        Ok(())
    }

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
        dsql::begin(conn, async |tx| {
            let reorg_tip = (step.reorgs > 0).then_some(step.tip);
            let reported = reported(tx, network, step.finality_source, reorg_tip).await?;
            write(tx, network, step, reported).await
        })
        .await
    }

    async fn write(
        conn: &mut Conn,
        network: &base::Network,
        step: &NetworkIndex,
        reported: Option<i64>,
    ) -> error::Result<()> {
        use diesel::dsl::case_when;
        use network_index::{blocks, checked_at, confirmed, failures, indexed, reorgs, tip};

        let position = |value: Option<u64>| value.map(int).transpose();
        let new_tip = int(step.tip)?;
        let new_confirmed = reported.unwrap_or(int(step.confirmed)?);
        let (new_indexed, new_checked_at) = (position(step.indexed)?, position(step.checked_at)?);
        let (new_blocks, new_reorgs, new_failures) =
            (int(step.blocks)?, int(step.reorgs)?, int(step.failures)?);
        let reorged = || (new_reorgs > 0).into_sql::<Bool>();
        let replace_confirmed = (reported.is_some() || new_reorgs > 0).into_sql::<Bool>();
        let known = new_indexed.into_sql::<Nullable<BigInt>>();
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
                tip.eq(
                    case_when(tip.lt(new_tip).or(reorged()), new_tip.into_sql::<BigInt>())
                        .otherwise(tip),
                ),
                confirmed.eq(case_when(
                    confirmed.lt(new_confirmed).or(replace_confirmed),
                    new_confirmed.into_sql::<BigInt>(),
                )
                .otherwise(confirmed)),
                indexed.eq(case_when(known.is_not_null(), known).otherwise(indexed)),
                blocks.eq(blocks + new_blocks),
                reorgs.eq(reorgs + new_reorgs),
                failures.eq(failures + new_failures),
            ))
            .execute(conn)
            .await?;
        if new_confirmed > new_tip {
            publish_report(conn, network, new_confirmed).await?;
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
