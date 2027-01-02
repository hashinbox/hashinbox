//! A JSON-RPC client over HTTP, built from small decorators that are each a
//! [`Client`]; callers are written against the trait, so a test can
//! substitute a scripted node.

mod client;
mod decorators;
mod endpoint;
mod error;
pub mod events;
mod http;
mod node;
mod policy;
#[cfg(feature = "testing")]
pub mod testing;
mod value;

use serde_json::Value;

pub use client::{
    Answer, BATCH_BASE, BATCH_PER_CALL, Batch, BoxFuture, Client, Repetition, Request, SEND_TIMEOUT,
};
pub use decorators::{
    Backoff, Counted, MakeSpan, Outcome, Retry, Snapshot, Spanned, Split, SplitParams, Statistics,
    Swap, Tally, Throttle, ThrottleParams, Traced,
};
pub use endpoint::{Endpoint, Params, Url};
pub use error::{Error, Failure};
pub use http::{Http, HttpParams};
pub use node::{Node, node};
pub use policy::{Policy, is_public_ip};
pub use value::RawJson;

/// One request of a [`Batch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// JSON-RPC method name.
    pub method: String,
    /// Positional (array) or named (object) parameters; anything else is rejected.
    pub params: Value,
}

impl Call {
    /// Builds a call; parameters are validated when the call executes.
    #[must_use]
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            method: method.into(),
            params,
        }
    }
}
