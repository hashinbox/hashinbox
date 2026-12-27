//! Postgres for an application, over diesel.
//!
//! Diesel stays the query layer; `dsql` adds what has to be written once:
//!
//! - [`Conn`], [`Backend`] and [`Pool`]: the connection, its database and the
//!   pool, configured by a [`Url`] alone: [`Pool::from_url`];
//! - [`Url`]: a database's URL, the pool's parameters in it; with
//!   `embedded=folder` the pool runs that Postgres itself;
//! - [`with_conn`]: a connection borrowed for one piece of work;
//! - [`begin`] and [`read`]: a write and a read transaction on a connection,
//!   passing through when it is already in one;
//! - [`Json`] and [`text!`]: column types stored as text;
//! - `sql_types::Amount` and [`sum_decimal()`]: exact amounts,
//!   `decimal::Decimal` in Rust;
//! - [`InsertAll`]: many rows in one go, `table.insert_all(conn, rows)`;
//!   never a loop of single inserts;
//! - [`Page`], [`Cursor`], [`Keyed`], [`Paged`], [`after`] and [`before`]:
//!   keyset paging, a key out as a cursor and back.
//!
//! Queries use [`prelude`], which brings diesel's prelude with diesel-async's
//! `RunQueryDsl`.

mod db;
mod decimal;
mod page;
mod server;
mod tx;
mod types;
mod url;

pub use db::{Backend, Conn, InsertAll, Pool, Pooled, with_conn};
pub use decimal::{sql_types, sum_decimal};
pub use page::{
    After, Before, Cursor, DEFAULT_LIMIT, Keyed, MAX_LIMIT, Page, PageError, Paged, after, before,
};
pub use tx::{begin, in_transaction, read};
pub use types::{Json, write_text};
pub use url::Url;

/// Diesel, for the paths [`text!`] expands to.
pub use diesel;
/// diesel-async, for what [`prelude`] does not bring.
pub use diesel_async;

/// Diesel's prelude, with diesel-async's `RunQueryDsl` in place of diesel's:
/// `.load(conn).await`.
pub mod prelude {
    pub use diesel::prelude::*;
    pub use diesel_async::{AsyncConnection, RunQueryDsl, SimpleAsyncConnection};

    pub use crate::InsertAll;
}
