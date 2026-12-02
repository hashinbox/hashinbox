//! [`MemoryStore`]: a [`Store`] in process memory: for tests, and the
//! reference of what each [`Store`] rule means.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use crate::{
    job::{Id, Job, Status, holds_place},
    storage::{Admission, Claim, Store, StoreError, Waiting},
};

/// Finished jobs kept for [`Store::get`]; older ones are forgotten.
const KEPT: usize = 1_024;

/// Jobs kept in memory, gone with the process: every unfinished job, and
/// the last `KEPT` (1 024) finished ones. Clones share the jobs.
#[derive(Clone, Default)]
pub struct MemoryStore(Arc<Mutex<Line>>);

/// The jobs in line order, the finished ones oldest first, and the last id
/// given.
#[derive(Default)]
struct Line {
    jobs: BTreeMap<Id, Job>,
    finished: VecDeque<Id>,
    last: u64,
}

impl MemoryStore {
    /// No jobs.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The jobs, whatever a panicking holder left: every write is one
    /// assignment.
    fn line(&self) -> MutexGuard<'_, Line> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Line {
    /// Keeps `job`, forgetting the oldest finished job past [`KEPT`].
    fn keep(&mut self, job: Job) {
        if job.status.is_finished() {
            self.finished.push_back(job.id);
        }
        self.jobs.insert(job.id, job);
        while self.finished.len() > KEPT {
            let Some(oldest) = self.finished.pop_front() else {
                break;
            };
            if self
                .jobs
                .get(&oldest)
                .is_some_and(|job| job.status.is_finished())
            {
                self.jobs.remove(&oldest);
            }
        }
    }

    /// The unfinished job of `job`'s kind on its topic, if any.
    fn holder(&self, job: &Job) -> Option<Id> {
        self.jobs
            .values()
            .find(|kept| {
                !kept.status.is_finished() && kept.kind == job.kind && kept.topic == job.topic
            })
            .map(|kept| kept.id)
    }
}

#[async_trait::async_trait]
impl Store for MemoryStore {
    async fn enqueue(&self, mut job: Job, unique: bool) -> Result<Admission, StoreError> {
        let mut line = self.line();
        if unique && let Some(held) = line.holder(&job) {
            return Ok(Admission::Duplicate(held));
        }
        line.last += 1;
        job.id = Id(line.last);
        let id = job.id;
        line.keep(job);
        Ok(Admission::Queued(id))
    }

    async fn claim(&self, claim: Claim<'_>) -> Result<Vec<Job>, StoreError> {
        let Claim {
            kind, now, until, ..
        } = claim;
        let mut line = self.line();
        let past: Vec<Job> = line
            .jobs
            .values()
            .filter(|job| job.kind == kind && job.is_expired(now))
            .cloned()
            .collect();
        for job in past {
            line.keep(job.fail("expired".into()));
        }
        if !claim.needs_selection() {
            return Ok(Vec::new());
        }
        let rows = line
            .jobs
            .values()
            .filter(|job| holds_place(job.status, job.run_at, job.attempts, now))
            .map(|job| Waiting {
                id: job.id,
                topic: Some(job.topic.clone()),
                running: job.status == Status::Running,
                candidate: job.kind == kind && job.is_due(now),
            })
            .collect();
        let selection = claim.select(rows);
        for (id, holder) in selection.skip {
            let job = line.jobs.remove(&id).expect("selected from this line");
            line.keep(job.skip(holder));
        }
        let mut claimed = Vec::with_capacity(selection.lease.len());
        for id in selection.lease {
            let job = line.jobs.get_mut(&id).expect("selected from this line");
            job.status = Status::Running;
            job.run_at = until;
            job.attempts = job.attempts.saturating_add(1);
            claimed.push(job.clone());
        }
        Ok(claimed)
    }

    async fn update(&self, job: Job, attempt: u32) -> Result<(), StoreError> {
        let mut line = self.line();
        let running = line
            .jobs
            .get(&job.id)
            .is_some_and(|kept| kept.status == Status::Running && kept.attempts == attempt);
        if !running {
            return Err(StoreError::Stale);
        }
        line.keep(job);
        Ok(())
    }

    async fn get(&self, id: Id) -> Result<Option<Job>, StoreError> {
        Ok(self.line().jobs.get(&id).cloned())
    }
}
