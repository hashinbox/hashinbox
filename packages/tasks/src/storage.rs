//! The queue's persistence port ([`Store`]), its change signal
//! ([`Changes`]) and [`Notifying`], a store that signals its writes. [`MemoryStore`](crate::MemoryStore) is the default store; a
//! durable one lives with its application and passes
//! [`store_contract`](crate::testing::store_contract).

use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use tokio::sync::watch;

use crate::{
    Topic,
    job::{Id, Job, Status, precedes},
    worker::OnLock,
};

/// Why a store operation failed.
#[derive(Debug)]
pub enum StoreError {
    /// The job cannot be stored as it is (e.g. a time above the storable
    /// range); writing it again fails again.
    Invalid(String),
    /// The backend failed, with its error; retryable as far as the queue
    /// knows.
    Backend(error::Error),
    /// The run a state belongs to has ended: the job no longer runs at that
    /// attempt, so the state is not written.
    Stale,
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(formatter, "invalid job: {reason}"),
            Self::Backend(error) => write!(formatter, "queue store failed: {error:#}"),
            Self::Stale => formatter.write_str("the run has ended"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Backend(error) => Some(error),
            _ => None,
        }
    }
}

/// A backend failure: `?` on the backend's own errors.
impl From<error::Error> for StoreError {
    fn from(error: error::Error) -> Self {
        Self::Backend(error)
    }
}

/// A stale run is aborted (reason `stale`), an invalid job an invalid
/// argument, a failed backend unavailable.
impl error::Classify for StoreError {
    fn kind(&self) -> error::Kind {
        match self {
            Self::Invalid(_) => error::Kind::InvalidArgument,
            Self::Backend(_) => error::Kind::Unavailable,
            Self::Stale => error::Kind::Aborted,
        }
    }

    fn reason(&self) -> Option<&'static str> {
        matches!(self, Self::Stale).then_some("stale")
    }
}

/// What [`Store::enqueue`] did with a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Stored as this job.
    Queued(Id),
    /// Not stored: this unfinished job of the same kind has its topic.
    Duplicate(Id),
}

/// Where jobs are kept, and the queue's rules over many jobs: what is due,
/// what may start, what has expired. The store owns the atomic write;
/// [`Claim::select`] decides which jobs to lease or skip after expiry.
/// Times are milliseconds since the Unix epoch.
///
/// Line order is [`Id`] order. Two jobs conflict when their topics do
/// ([`crate::Topic::conflicts`]). A job *holds its place* while it runs, or
/// while it is pending and either due or retried before (`attempts > 0`):
/// a job waiting for a fresh run blocks nobody until it is due.
///
/// A claimed job runs under a lease: its `run_at` is when the lease ends.
/// Past it the job may be claimed again, as if pending, so a run whose
/// outcome was never stored (a dead process, a write that failed) heals by
/// itself.
///
/// A store retries its own transient failures; an error it returns is
/// final for that call.
#[async_trait::async_trait]
pub trait Store: Send + Sync {
    /// Stores `job` as the next [`Id`]; when `unique`, refuses it while an
    /// unfinished job of its kind has its topic. Atomic.
    async fn enqueue(&self, job: Job, unique: bool) -> Result<Admission, StoreError>;

    /// Fails expired jobs of this kind with reason `expired`, then leases up to
    /// `limit` due, unblocked jobs oldest first. Each lease counts an attempt
    /// and ends at `until`.
    /// With [`OnLock::Skip`], a blocked job gives way even at capacity. Its
    /// reason names the holder (`skipped: {id}`). Later jobs in this claim
    /// see its place as free. Atomic.
    async fn claim(&self, claim: Claim<'_>) -> Result<Vec<Job>, StoreError>;

    /// Stores `job` (a run's saved state, or how it ended) only while the
    /// stored job runs the claim of `attempt` (its `attempts` when
    /// claimed); [`StoreError::Stale`] otherwise, so a write of a run that
    /// already ended never undoes how it ended.
    async fn update(&self, job: Job, attempt: u32) -> Result<(), StoreError>;

    /// The job `id`; `None` when unknown.
    async fn get(&self, id: Id) -> Result<Option<Job>, StoreError>;
}

/// What [`Store::claim`] claims.
#[derive(Clone, Copy, Debug)]
pub struct Claim<'a> {
    /// The kind of job.
    pub kind: &'a str,
    /// At most this many.
    pub limit: usize,
    /// Whether a due job waits or gives way to a job holding its topic.
    pub on_lock: OnLock,
    /// The time due is judged at.
    pub now: u64,
    /// When the claimed runs' lease ends: their `run_at`.
    pub until: u64,
}

/// The scheduling fields of an unfinished job, keyed as its store keeps it.
pub struct Waiting<I> {
    /// Identity and queue order.
    pub id: I,
    /// The topic held by this job, if readable.
    pub topic: Option<Topic>,
    /// A running job also blocks earlier conflicting jobs.
    pub running: bool,
    /// Whether this job is due and belongs to the claiming worker.
    pub candidate: bool,
}

impl<I: Copy + Ord> Waiting<I> {
    fn blocks(&self, job: &Self) -> bool {
        let (Some(held), Some(wanted)) = (&self.topic, &job.topic) else {
            return false;
        };
        precedes(self.id, self.running, job.id) && held.conflicts(wanted)
    }
}

/// Changes to write together before releasing the queue.
pub struct Selection<I> {
    /// Jobs to lease in queue order.
    pub lease: Vec<I>,
    /// Skipped jobs paired with the holder they yielded to.
    pub skip: Vec<(I, I)>,
}

impl Claim<'_> {
    /// A full worker can still skip a blocked job.
    #[must_use]
    pub fn needs_selection(&self) -> bool {
        self.limit > 0 || self.on_lock == OnLock::Skip
    }

    /// Leases and skips from the jobs that hold a place after expiry (see [`Store`]).
    #[must_use]
    pub fn select<I: Copy + Ord>(&self, mut line: Vec<Waiting<I>>) -> Selection<I> {
        line.sort_unstable_by_key(|row| row.id);
        let mut lease = Vec::new();
        let mut skip = Vec::new();
        for i in 0..line.len() {
            let room = lease.len() < self.limit;
            if !room && self.on_lock == OnLock::Wait {
                break;
            }
            let job = &line[i];
            if !job.candidate {
                continue;
            }
            let holder = line.iter().find(|other| other.blocks(job));
            if let Some(holder) = holder {
                if self.on_lock == OnLock::Skip {
                    skip.push((job.id, holder.id));
                    line[i].topic = None;
                }
            } else if room {
                lease.push(job.id);
                line[i].running = true;
            }
        }
        Selection { lease, skip }
    }
}

/// When a kind's queue should look at the store again.
pub trait Changes: Send + Sync {
    /// Marked changed when what `kind` may start could have changed: a job
    /// of `kind` enqueued, or any run ended (it may unblock a job of
    /// `kind`). It carries nothing: a look at the store tells what changed,
    /// so changes seen together are seen as one.
    fn changes(&self, kind: &str) -> watch::Receiver<()>;
}

/// `inner`, signalling each kind after every write that may change what it
/// starts. Clones share the signals.
#[derive(Clone)]
pub struct Notifying<S> {
    inner: S,
    kinds: Arc<Mutex<HashMap<String, watch::Sender<()>>>>,
}

impl<S> Notifying<S> {
    /// `inner`, signalling its writes.
    #[must_use]
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            kinds: Arc::default(),
        }
    }

    /// Signals every kind: for jobs written outside [`Store`].
    pub fn notify(&self) {
        for sender in self.kinds().values() {
            sender.send_replace(());
        }
    }

    /// Signals `kind`.
    fn notify_kind(&self, kind: &str) {
        if let Some(sender) = self.kinds().get(kind) {
            sender.send_replace(());
        }
    }

    /// Each kind's signal, whatever a panicking holder left: every write is
    /// one insert.
    fn kinds(&self) -> MutexGuard<'_, HashMap<String, watch::Sender<()>>> {
        self.kinds.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait::async_trait]
impl<S: Store> Store for Notifying<S> {
    async fn enqueue(&self, job: Job, unique: bool) -> Result<Admission, StoreError> {
        let kind = job.kind.clone();
        let admission = self.inner.enqueue(job, unique).await?;
        if matches!(admission, Admission::Queued(_)) {
            self.notify_kind(&kind);
        }
        Ok(admission)
    }

    async fn claim(&self, claim: Claim<'_>) -> Result<Vec<Job>, StoreError> {
        self.inner.claim(claim).await
    }

    async fn update(&self, job: Job, attempt: u32) -> Result<(), StoreError> {
        let ended = job.status != Status::Running;
        self.inner.update(job, attempt).await?;
        // A run that ended frees its topic, for any kind, and its slot.
        if ended {
            self.notify();
        }
        Ok(())
    }

    async fn get(&self, id: Id) -> Result<Option<Job>, StoreError> {
        self.inner.get(id).await
    }
}

impl<S: Send + Sync> Changes for Notifying<S> {
    fn changes(&self, kind: &str) -> watch::Receiver<()> {
        self.kinds()
            .entry(kind.to_owned())
            .or_insert_with(|| watch::Sender::new(()))
            .subscribe()
    }
}
