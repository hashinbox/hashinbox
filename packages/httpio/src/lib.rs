//! Universal axum pieces, no application types:
//!
//! - [`Cookie`]: read, set and cleared;
//! - [`middleware`]: one job each (the request's bearer token, error
//!   handling, a verified JWT);
//! - [`Mount`]: embedded files and single-page apps;
//! - [`Router`]: routes grouped by the middleware they use;
//! - [`sse`]: event streams in short-lived responses that reconnect.

mod cookie;
mod files;
pub mod middleware;
mod router;
pub mod sse;

pub use cookie::{Cookie, SetCookie};
pub use files::{Cache, Embedded, Mount, Root};
pub use router::{Router, Use};
