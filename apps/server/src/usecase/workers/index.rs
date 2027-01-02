//! The index job: one server job per `enabled` network, never finished. Each
//! run steps the network's shared indexer (`base::Indexer::next`), writes each
//! step to its `network_index` row, and asks to run again: at once while
//! behind, one interval later once at the tip. A network whose every server
//! node is disabled stops (`Ack::Idle`), asking nothing; enabling or adding a
//! server node queues it again (`usecase::networks`).
//!
//! At the tip it queues a triggers job ONLY for organizations that have at
//! least one enabled trigger on that network.
//!
//! Its `before` enqueues one per enabled network when its queue starts, unique
//! per network. Its topic (`index:chain:network`) has `q.org_id = NULL` and
//! conflicts with nothing else.

use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use base::{Chain, Network, Next, Stats};
use serde::{Deserialize, Serialize};
use tasks::{Ack, Context, Policy, Store, StoreError, Topic, Worker, millis};
use tracing::Instrument as _;

use super::{
    FOREVER,
    trigger::{Round, Target as TriggerTarget},
};
use crate::{
    db::Db,
    models::{self, network, trigger},
    usecase::{Containers, Served as _, server_network_span, tasks::Queue},
};

/// The job kind.
pub(crate) const KIND: &str = "index";

/// Steps per run: at most this many batches before the job yields.
const STEPS: usize = 10;

/// The longest run: above one slow step (~3 min, docs/issues.md T1), so a
/// run makes progress; past it the run is dropped and retried.
const TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The longest one step may take, well below [`TIMEOUT`]: past it the run
/// is retried, the step's timeout its reason.
const STEP: Duration = Duration::from_secs(60);

/// The network an index job steps (no `org` field -> `q.org_id = NULL`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Target {
    pub(crate) chain: String,
    pub(crate) network: String,
}

impl Target {
    /// `network`.
    pub(crate) fn new(network: &Network) -> Self {
        Self {
            chain: network.chain.as_str().to_owned(),
            network: network.name.clone(),
        }
    }

    /// Its network.
    pub(crate) fn network(&self) -> Network {
        Network::new(Chain::new(&self.chain), &self.network)
    }

    /// `chain:network`: one topic segment naming the network.
    pub(crate) fn segment(&self) -> String {
        format!("{}:{}", self.chain, self.network)
    }
}

/// Steps every enabled network's shared server indexer.
pub(crate) struct Index {
    containers: Arc<Containers>,
    db: Db,
    queue: Queue,
    /// Each indexer's stats as last written: a step writes what grew since.
    saved: Mutex<BTreeMap<Network, Stats>>,
    /// The longest one step may take: [`STEP`].
    step: Duration,
}

impl Index {
    pub(crate) fn new(containers: Arc<Containers>, db: Db, queue: Queue) -> Self {
        Self {
            containers,
            db,
            queue,
            saved: Mutex::default(),
            step: STEP,
        }
    }

    /// Its steps cut at `step` (tests).
    #[cfg(test)]
    pub(crate) const fn with_step(mut self, step: Duration) -> Self {
        self.step = step;
        self
    }
}

impl Worker for Index {
    const KIND: &'static str = KIND;
    /// Four networks step at once, each run within [`TIMEOUT`], retried for
    /// ever: the job never ends, one per network. Its schedule is its own:
    /// each run answers `Again` at its network's interval.
    const POLICY: Policy = Policy {
        unique: true,
        concurrency: NonZeroUsize::new(4).unwrap(),
        timeout: TIMEOUT,
        retry: FOREVER,
        ..Policy::DEFAULT
    };
    type Input = Target;
    type State = ();

    /// `index:chain:network`: server-owned, conflicts with nothing else.
    fn topic(target: &Target) -> Option<Topic> {
        Topic::new([format!("index:{}", target.segment())])
    }

    /// Up to [`STEPS`] steps of the shared server indexer. Runs in a server
    /// network span (`org_id = NULL`); per-org legs/founds/settles open their
    /// own `org` span.
    async fn run(&self, cx: Context<'_, Target, ()>) -> Ack {
        let span = server_network_span(&cx.input().network());
        self.steps(cx).instrument(span).await
    }

    /// One server job per enabled network.
    async fn before(&self, store: &dyn Store) -> Result<(), StoreError> {
        let enabled = dsql::with_conn(&self.db, network::db::find_enabled).await?;
        for network in enabled {
            Self::enqueue(store, &Target::new(&network)).await?;
        }
        Ok(())
    }
}

impl Index {
    /// A run's steps: see [`Worker::run`].
    async fn steps(&self, cx: Context<'_, Target, ()>) -> Ack {
        let target = cx.input().clone();
        let network = target.network();
        let now = tasks::now();
        let container = match self.containers.server().await {
            Ok(container) => container,
            Err(error) => return Ack::from(error),
        };
        let service = match container.service(&network) {
            Ok(service) => service,
            Err(error) => return Ack::Fail(format!("{error:#}")),
        };
        let (indexer, confirmations) = (service.indexer.clone(), service.confirmations);
        let later = now.saturating_add(millis(indexer.interval()));
        // No server node to ask: the job stops; enabling a node queues it again.
        if !container.has_node(&network) {
            return Ack::Idle;
        }
        let mut closed = None;
        for _ in 0..STEPS {
            let Ok(next) = tokio::time::timeout(self.step, indexer.next()).await else {
                let seconds = self.step.as_secs_f64();
                return Ack::Retry(format!("an index step timed out after {seconds} s"));
            };
            let after = indexer.stats();
            let before = self.saved().get(&network).cloned().unwrap_or_default();
            if after.failures > before.failures {
                closed.clone_from(&after.error);
            }
            // No tip yet: no row to write.
            if let Some(step) =
                models::NetworkIndex::step(&before, &after, confirmations, tasks::now())
            {
                let saved = dsql::with_conn(&self.db, async |c| {
                    models::network_index::db::upsert(c, &network, &step).await
                });
                if let Err(error) = saved.await {
                    return Ack::from(error);
                }
            }
            let tip = after.tip;
            self.saved().insert(network.clone(), after);
            match next {
                // A step that reached the tip is at it too: on a chain that
                // always has a new block, it is the only way there.
                Ok(Next::Indexed(header)) if tip.is_none_or(|tip| header.position < tip) => {}
                Ok(Next::Reorged(_)) => {}
                Ok(Next::Idle | Next::Indexed(_)) => {
                    let reason = self.enqueue_triggers(&network).await;
                    return Ack::Again(later, reason.or(closed));
                }
                // Its last server node went during the step: stopped as above.
                Err(_) if !container.has_node(&network) => return Ack::Idle,
                Err(error) => return Ack::from(error),
            }
        }
        Ack::Again(now, closed)
    }

    /// Enqueues one trigger round per organization that has at least one
    /// enabled trigger on `network`; returns the first error text if any.
    async fn enqueue_triggers(&self, network: &Network) -> Option<String> {
        let orgs = match dsql::with_conn(&self.db, async |c| {
            trigger::db::find_orgs_with_enabled(c, network).await
        })
        .await
        {
            Ok(orgs) => orgs,
            Err(error) => return Some(error.to_string()),
        };
        let mut failed = None;
        for org in orgs {
            if let Err(error) = Round::enqueue(&self.queue, &TriggerTarget::new(org, network)).await
            {
                failed.get_or_insert_with(|| error.to_string());
            }
        }
        failed
    }

    fn saved(&self) -> std::sync::MutexGuard<'_, BTreeMap<Network, Stats>> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
