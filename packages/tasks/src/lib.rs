//! A job queue: a worker per kind of job, a store with an in-memory default,
//! and an executor running a queue per worker.

pub mod events;
#[cfg(feature = "runner")]
mod executor;
mod job;
mod memory;
mod storage;
#[cfg(feature = "testing")]
pub mod testing;
mod topic;
mod worker;

#[cfg(feature = "runner")]
pub use executor::{Executor, Queue, Running, Task, Tasks};
pub use job::{Id, Job, Status, blocks, millis, now};
pub use memory::MemoryStore;
pub use storage::{Admission, Changes, Claim, Notifying, Selection, Store, StoreError, Waiting};
pub use topic::Topic;
pub use worker::{Ack, Context, OnLock, Policy, Retry, Worker};
