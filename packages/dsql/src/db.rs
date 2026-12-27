//! The pool of a Postgres database, and its connections.

use std::{future::Future, sync::Arc, time::Duration};

use diesel::{ConnectionError, Insertable, QueryResult, Table, query_builder::InsertStatement};
use diesel_async::{
    AnsiTransactionManager,
    pooled_connection::{AsyncDieselConnectionManager, ManagerConfig, RecyclingMethod, deadpool},
};
use error::Wrap as _;
use rustls_platform_verifier::BuilderVerifierExt as _;
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::{Url, server::Server};

/// A connection: natively async.
pub type Conn = diesel_async::AsyncPgConnection;

/// The database, for `ToSql`/`FromSql`.
pub type Backend = diesel::pg::Pg;

/// How a write starts: each statement sees what was committed before it.
pub(crate) const WRITE: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";

/// How a read starts: one snapshot, in which Postgres refuses a write.
pub(crate) const READ: &str = "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY";

/// A lent connection; `&mut pooled` is a `&mut Conn`. Dropped, it goes back
/// to the pool. Recycling discards connections with an open Diesel-managed
/// transaction instead of lending them again; closing rolls that transaction
/// back. Raw SQL transaction commands bypass that tracking: use [`crate::begin`]
/// and [`crate::read`].
pub type Pooled = deadpool::Object<Conn>;

/// The pool: connections opened as they are asked for, up to
/// [`Url::max_size`], each waited for at most [`Url::wait_timeout`].
/// Clones share it, and the embedded Postgres it runs, stopped by
/// [`Pool::close`] or with the last clone.
#[derive(Clone)]
pub struct Pool {
    connections: deadpool::Pool<Conn>,
    wait: Duration,
    server: Option<Arc<Server>>,
}

impl Pool {
    /// The pool of `url`; opens no connection yet. When `url` has a folder
    /// ([`Url::embedded`]) it runs that Postgres first: the first time it is
    /// downloaded there, and `url`'s user and database created. Needs Tokio's
    /// time and I/O drivers.
    ///
    /// # Errors
    ///
    /// Invalid when `url` is ([`Url::validate`]). For an embedded one, a failed
    /// precondition when another process runs it, or when the download is not
    /// the Postgres this build trusts; unavailable when it does not start.
    pub async fn from_url(url: Url) -> error::Result<Self> {
        url.validate()?;
        let (size, wait) = (url.max_size()?, url.wait_timeout()?);
        let mut server = Server::from_url(&url)?;
        let database = match &mut server {
            Some(server) => {
                server.run().await?;
                server.database().clone()
            }
            None => url.config()?,
        };
        // For the URL's `sslmode`: a certificate that does not verify by the
        // system's roots fails the connection, never retried without TLS.
        let provider = rustls::crypto::ring::default_provider();
        let tls = rustls::ClientConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .wrap(error::Kind::Internal)?
            .with_platform_verifier()
            .with_no_client_auth();
        let tls = MakeRustlsConnect::new(tls);
        let mut config = ManagerConfig::default();
        // A lent connection is not pinged first: a broken one fails its query.
        config.recycling_method = RecyclingMethod::Fast;
        config.custom_setup = Box::new(move |_url| {
            let (database, tls) = (database.clone(), tls.clone());
            Box::pin(async move {
                let (client, connection) = database.connect(tls).await.map_err(|error| {
                    let error = error::Error::wrap(error::Kind::Unavailable, error);
                    ConnectionError::BadConnection(error.to_string())
                })?;
                Conn::try_from_client_and_connection(client, connection).await
            })
        });
        let manager =
            AsyncDieselConnectionManager::<Conn>::new_with_config(url.to_string(), config);
        let connections = deadpool::Pool::builder(manager)
            .max_size(size)
            .wait_timeout(Some(wait))
            .runtime(::deadpool::Runtime::Tokio1)
            .build()
            .wrap(error::Kind::Internal)?;
        Ok(Self {
            connections,
            wait,
            server: server.map(Arc::new),
        })
    }

    /// Lends no connection any more, to any clone, and stops the embedded
    /// Postgres.
    ///
    /// # Errors
    ///
    /// Unavailable when that does not stop.
    pub async fn close(&self) -> error::Result<()> {
        self.connections.close();
        match &self.server {
            Some(server) => server.stop().await,
            None => Ok(()),
        }
    }

    /// A connection, opened if none is free.
    ///
    /// # Errors
    ///
    /// Unavailable when none is free within [`Url::wait_timeout`], or a
    /// new connection does not open or set up.
    pub async fn conn(&self) -> error::Result<Pooled> {
        self.connections.get().await.map_err(|error| {
            let message = match &error {
                ::deadpool::managed::PoolError::Timeout(_) => {
                    format!("no connection within {:?}", self.wait)
                }
                error => format!("no connection: {error}"),
            };
            error::Error::unavailable(message).caused_by(error)
        })
    }
}

impl AsRef<Self> for Pool {
    fn as_ref(&self) -> &Self {
        self
    }
}

/// Borrows a connection from `pool`, runs `work` on it and gives it back,
/// with no transaction (run [`crate::begin`] or [`crate::read`] inside for
/// one): `dsql::with_conn(&pool, model::db::find_all)`.
///
/// # Errors
///
/// When no connection is lent ([`Pool::conn`]), or `work`'s.
pub async fn with_conn<T, E>(
    pool: impl AsRef<Pool>,
    work: impl AsyncFnOnce(&mut Conn) -> Result<T, E>,
) -> error::Result<T>
where
    E: Into<error::Error>,
{
    let mut conn = pool.as_ref().conn().await?;
    work(&mut conn).await.map_err(Into::into)
}

/// Starts a transaction on `conn` with `sql`.
pub(crate) async fn start(conn: &mut Conn, sql: &'static str) -> QueryResult<()> {
    AnsiTransactionManager::begin_transaction_sql(conn, sql).await
}

/// The statement `rows` make for `table`.
type Statement<T, R> = InsertStatement<T, <Vec<R> as Insertable<T>>::Values>;

/// Inserts many rows into a table: `leg::table.insert_all(tx, rows)`, never a
/// loop of single inserts: that pays one round trip per row.
pub trait InsertAll: Table + Sized {
    /// Inserts `rows` in one multi-row statement; how many it inserted. No
    /// rows: none, nothing asked.
    fn insert_all<R>(
        self,
        conn: &mut Conn,
        rows: Vec<R>,
    ) -> impl Future<Output = QueryResult<usize>> + Send
    where
        Self: Send,
        R: Send,
        Vec<R>: Insertable<Self>,
        Statement<Self, R>: diesel_async::methods::ExecuteDsl<Conn> + Send;
}

impl<T: Table> InsertAll for T {
    async fn insert_all<R>(self, conn: &mut Conn, rows: Vec<R>) -> QueryResult<usize>
    where
        Self: Send,
        R: Send,
        Vec<R>: Insertable<Self>,
        Statement<Self, R>: diesel_async::methods::ExecuteDsl<Conn> + Send,
    {
        if rows.is_empty() {
            return Ok(0);
        }
        let statement = diesel::insert_into(self).values(rows);
        diesel_async::RunQueryDsl::execute(statement, conn).await
    }
}
