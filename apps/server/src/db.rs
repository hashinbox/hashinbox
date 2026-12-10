//! The build's database as one bounded pool ([`Db`], over `dsql`), with
//! application connection setup and the selected initial schema.
//!
//! Code takes a connection ([`Db::conn`]) and runs `dsql`'s transactions on
//! it. SQLite `serve` initializes new files; `migration` initializes a schema
//! with no existing relations. PG currently provides settings and the market
//! catalogue only.

#[cfg_attr(feature = "sqlite", path = "db/sqlite.rs")]
#[cfg_attr(feature = "pg", path = "db/pg.rs")]
mod backend;

use error::Context as _;

pub(crate) use backend::Storage;

diesel::define_sql_function! {
    /// Exact sum of decimal texts; NULL when one does not decode.
    #[aggregate]
    #[sql_name = "SUM_DECIMAL"]
    fn sum_decimal(amount: diesel::sql_types::Text) -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

diesel::define_sql_function! {
    /// `COALESCE(a, b)`: `a`, or `b` when `a` is NULL. Built in on every
    /// backend; nothing registers it.
    #[sql_name = "COALESCE"]
    fn coalesce<T: diesel::sql_types::SingleValue>(a: diesel::sql_types::Nullable<T>, b: T) -> T;
}

diesel::define_sql_function! {
    /// Whether two job topics may not run at once ([`tasks::Topic::conflicts`]);
    /// false when either is not a topic.
    #[sql_name = "CONFLICTS"]
    fn conflicts(a: diesel::sql_types::Text, b: diesel::sql_types::Text) -> diesel::sql_types::Bool;
}

diesel::define_sql_function! {
    /// Whether job `id` (`status`, `run_at`, `attempts`) blocks job `job` at
    /// `now`, their topics conflicting ([`tasks::blocks`]).
    #[sql_name = "BLOCKS"]
    fn blocks(
        id: diesel::sql_types::BigInt,
        status: diesel::sql_types::Integer,
        run_at: diesel::sql_types::BigInt,
        attempts: diesel::sql_types::Integer,
        job: diesel::sql_types::BigInt,
        now: diesel::sql_types::BigInt
    ) -> diesel::sql_types::Bool;
}

/// The selected database's bounded pool. Clones share the pool.
#[derive(Clone)]
pub(crate) struct Db {
    pool: dsql::Pool,
}

/// So `dsql::with_conn(&db, ..)` borrows from its pool.
impl AsRef<dsql::Pool> for Db {
    fn as_ref(&self) -> &dsql::Pool {
        &self.pool
    }
}

impl Db {
    fn from_config(mut config: dsql::Config) -> error::Result<Self> {
        config.max_size = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 16));
        let pool = dsql::Pool::open(config).context("database pool did not open")?;
        Ok(Self { pool })
    }

    /// Initializes a database schema that has no existing relations, applying
    /// this build's schema and seed in one write. It does not upgrade or reseed
    /// an existing database.
    ///
    /// # Errors
    ///
    /// When the database schema already contains relations, or schema/seed
    /// application fails.
    pub(crate) async fn migrate(&self) -> error::Result<()> {
        use dsql::prelude::{RunQueryDsl as _, SimpleAsyncConnection as _};

        #[derive(diesel::QueryableByName)]
        struct Occupied {
            #[diesel(sql_type = diesel::sql_types::Bool)]
            value: bool,
        }
        let mut conn = self.conn().await?;
        dsql::begin(&mut conn, async |tx| {
            let occupied: Occupied = diesel::sql_query(backend::OCCUPIED_SQL)
                .get_result(tx)
                .await?;
            error::ensure!(
                !occupied.value,
                InvalidArgument,
                "database schema already contains relations; migration only initializes an empty schema"
            );
            tx.batch_execute(backend::INIT_SQL).await?;
            Ok(())
        })
        .await
    }

    /// A pooled connection: `dsql::begin` / `dsql::read` on it.
    ///
    /// # Errors
    ///
    /// When no connection is lent.
    pub(crate) async fn conn(&self) -> error::Result<dsql::Pooled> {
        self.pool
            .conn()
            .await
            .context("database could not lend a connection")
    }
}
