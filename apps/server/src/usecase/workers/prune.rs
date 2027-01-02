//! The prune job: one, never finished. Every [`PERIOD`] it deletes the
//! recurring jobs ([`RECURRING`]) that succeeded, or were skipped, more than
//! [`KEEP`] ago. Such a triggers job holds nothing that is not kept elsewhere (its runs
//! in `trigger_run`), so its row is only noise in the queue. Other jobs stay
//! (a broadcast is the record of a send), as do failed ones: their reason is
//! what tells why something did not happen. Then, per network, it deletes
//! the blocks below its line that nothing needs (`block::db::delete_unused_below`), one
//! write per network: on a chain that reads balances, its indexer's last
//! final block; else its stored tip less its `max_depth`. With the jobs, it
//! deletes the kept `debug` and `trace` log entries older than
//! [`ROUTINE_KEPT`], and every one older than [`HISTORY_KEPT`]; then each
//! job's entries but its newest [`LOGS_PER_JOB`] (a long-lived index job is
//! capped, a payment keeps its whole story), and the entries of no job but
//! each network's (and no network's) newest [`LOGS_PER_NETWORK`].
//!
//! Its `before` enqueues it when its queue starts; it is unique. Its topic (`prune`)
//! conflicts with nothing else.

use std::{sync::Arc, time::Duration};

use tasks::{Ack, Context, Policy, Store, StoreError, Topic, Worker, millis};

use super::{FOREVER, TIMEOUT, trigger};
use crate::{
    db::Db,
    models::{Network, block, log, network, task},
    usecase::{Containers, containers::Container},
};

/// The job kind.
pub(crate) const KIND: &str = "prune";

/// The kinds pruned: recurring jobs that finish, a new one each time. The
/// other recurring jobs (index, pending, prune) are one row each, never
/// finished.
const RECURRING: [&str; 1] = [trigger::KIND];

/// How often succeeded jobs are looked for.
const PERIOD: Duration = Duration::from_secs(60 * 60);

/// How long a succeeded job is kept after it last changed.
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a `debug` or `trace` log entry is kept.
const ROUTINE_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long any other log entry is kept.
const HISTORY_KEPT: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The most log entries one job keeps, newest first.
const LOGS_PER_JOB: i64 = 10_000;

/// The most log entries of no job one network of an organization keeps, and
/// one organization and the server outside any network, newest first.
const LOGS_PER_NETWORK: i64 = 10_000;

/// Deletes the jobs that succeeded long enough ago, and the blocks nothing
/// needs.
pub(crate) struct Prune {
    db: Db,
    containers: Arc<Containers>,
}

impl Prune {
    pub(crate) const fn new(db: Db, containers: Arc<Containers>) -> Self {
        Self { db, containers }
    }

    /// Prunes the shared blocks of each network below its line ([`line()`]),
    /// one write per network.
    ///
    /// # Errors
    ///
    /// When a read or a write fails.
    pub(crate) async fn blocks(&self) -> error::Result<()> {
        let container = self.containers.server().await?;
        dsql::with_conn(&self.db, async |c| {
            for network in network::db::find_all(c).await? {
                let Some(line) = line(&container, &self.containers, &network) else {
                    continue;
                };
                let (network, line) = (network.key(), i64::try_from(line)?);
                block::db::delete_unused_below(c, &network, line).await?;
            }
            Ok::<_, error::Error>(())
        })
        .await
    }
}

/// Below what `network`'s blocks may go: on a chain that reads balances the
/// lower of its indexer's read line and last confirmed block (nothing below
/// it is read or backfilled again — `confirmed` on Ethereum/BNB, `tip -
/// read_depth` on Solana); else its stored tip less its effective `max_depth`.
/// `None`: not yet, or never.
fn line(container: &Container, containers: &Containers, network: &Network) -> Option<u64> {
    if let Ok(service) = container.service(&network.key())
        && service.balances.is_some()
    {
        let stats = service.indexer.stats();
        return stats
            .line
            .zip(stats.confirmed)
            .map(|(read_line, confirmed)| read_line.min(confirmed));
    }
    let tip = network.index.as_ref()?.tip?;
    Some(tip.saturating_sub(containers.max_depth(network)?))
}

impl Worker for Prune {
    const KIND: &'static str = KIND;
    /// One at all, retried for ever.
    const POLICY: Policy = Policy {
        unique: true,
        timeout: TIMEOUT,
        retry: FOREVER,
        ..Policy::DEFAULT
    };
    type Input = ();
    type State = ();

    /// `prune`: it conflicts with nothing else.
    fn topic((): &()) -> Option<Topic> {
        Topic::new([KIND])
    }

    /// Deletes what succeeded before [`KEEP`] ago, the log entries before
    /// [`ROUTINE_KEPT`] (`debug`, `trace`) or [`HISTORY_KEPT`] ago and those
    /// past [`LOGS_PER_JOB`] or [`LOGS_PER_NETWORK`], then
    /// prunes blocks ([`Self::blocks`]); a failed read or write retries.
    async fn run(&self, _cx: Context<'_, (), ()>) -> Ack {
        let now = tasks::now();
        let (Ok(before), Ok(routine_before), Ok(history_before)) = (
            i64::try_from(now.saturating_sub(millis(KEEP))),
            i64::try_from(now.saturating_sub(millis(ROUTINE_KEPT))),
            i64::try_from(now.saturating_sub(millis(HISTORY_KEPT))),
        ) else {
            return Ack::Fail("now is above range".into());
        };
        let pruned = async {
            let mut conn = self.db.conn().await?;
            dsql::begin(&mut conn, async |tx| {
                task::db::delete_done_before(tx, &RECURRING, before).await?;
                log::db::delete_before(tx, routine_before, history_before).await?;
                log::db::delete_beyond_per_job(tx, LOGS_PER_JOB).await?;
                log::db::delete_jobless_beyond_per_network(tx, LOGS_PER_NETWORK).await?;
                Ok::<_, error::Error>(())
            })
            .await?;
            drop(conn);
            self.blocks().await
        }
        .await;
        match pruned {
            Ok(()) => Ack::Again(tasks::now().saturating_add(millis(PERIOD)), None),
            Err(error) => Ack::from(error),
        }
    }

    /// The one prune job.
    async fn before(&self, store: &dyn Store) -> Result<(), StoreError> {
        Self::enqueue(store, &()).await.map(|_| ())
    }
}
