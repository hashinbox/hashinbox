//! The build's database as one bounded pool ([`Db`], over `dsql`), with
//! application connection setup and the selected initial schema.
//!
//! Code takes a connection ([`Db::conn`]) and runs `dsql`'s transactions on
//! it. SQLite `serve` initializes new files; `migration` initializes a schema
//! with no existing relations. PG currently provides settings and the market
//! catalogue only.

#[cfg(feature = "sqlite")]
use std::{path::Path, sync::Arc, time::Duration};

#[cfg(feature = "sqlite")]
use diesel::{QueryResult, SqliteConnection, connection::SimpleConnection as _};
use error::Context as _;
#[cfg(feature = "sqlite")]
use error::{Kind, Wrap as _};

dsql::sqlite! {
/// How long a statement waits for another connection's lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The server's own setup of every connection, after `dsql`'s
/// (`busy_timeout`, WAL, foreign keys): its pragmas and SQL functions.
fn on_connect(connection: &mut SqliteConnection) -> QueryResult<()> {
    connection.batch_execute("PRAGMA synchronous = FULL; PRAGMA temp_store = MEMORY;")?;
    register(connection)
}
}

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

dsql::sqlite! {
/// `SUM_DECIMAL`'s running sum: `None` once a value does not decode.
struct SumDecimal(Option<base::Decimal>);

impl Default for SumDecimal {
    fn default() -> Self {
        Self(Some(base::Decimal::zero()))
    }
}

impl diesel::sqlite::SqliteAggregateFunction<String> for SumDecimal {
    type Output = Option<String>;

    fn step(&mut self, amount: String) {
        self.0 = self
            .0
            .take()
            .zip(amount.parse::<base::Decimal>().ok())
            .map(|(sum, amount)| sum + amount);
    }

    fn finalize(sum: Option<Self>) -> Option<String> {
        sum.unwrap_or_default().0.map(|sum| sum.to_string())
    }
}

/// Registers the SQL functions every connection has (`SUM_DECIMAL`,
/// `CONFLICTS`, `BLOCKS`).
///
/// # Errors
///
/// When SQLite refuses one.
pub(crate) fn register(connection: &mut SqliteConnection) -> QueryResult<()> {
    sum_decimal_utils::register_impl::<SumDecimal, _>(connection)?;
    conflicts_utils::register_impl(connection, |a: String, b: String| {
        tasks::Topic::parse(&a)
            .zip(tasks::Topic::parse(&b))
            .is_some_and(|(a, b)| a.conflicts(&b))
    })?;
    blocks_utils::register_impl(
        connection,
        |id: i64, status: i32, run_at: i64, attempts: i32, job: i64, now: i64| {
            let unsigned = |value: i64| u64::try_from(value).unwrap_or(0);
            tasks::blocks(
                tasks::Id(unsigned(id)),
                crate::models::task::status_of(status),
                unsigned(run_at),
                u32::try_from(attempts).unwrap_or(0),
                tasks::Id(unsigned(job)),
                unsigned(now),
            )
        },
    )
}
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
    /// Opens the SQLite file at `path` (absolute). A new file (absent or
    /// empty) is created first: its folder, then the schema and its starting
    /// rows ([`Db::migrate`]), logged `app.db.created`. An existing file is
    /// opened as it is.
    ///
    /// # Errors
    ///
    /// When the path is relative, the file is not readable, its folder is
    /// not created, the pool does not open or the schema does not apply.
    #[cfg(feature = "sqlite")]
    pub(crate) async fn open_or_create(path: &Path) -> error::Result<Self> {
        error::ensure!(
            path.is_absolute(),
            InvalidArgument,
            "sqlite path must be absolute"
        );
        let url = path.to_str().context("sqlite path is not UTF-8")?;
        let new = match std::fs::metadata(path) {
            Ok(file) => file.len() == 0,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => error::bail!(
                error::Error::wrap(Kind::Unavailable, error).context("sqlite file is not readable")
            ),
        };
        if !new {
            return Self::open(url);
        }
        let db = Self::open(url)?;
        db.migrate().await?;
        tracing::info!(target: crate::events::APP_DB_CREATED, path = %path.display());
        Ok(db)
    }

    /// Opens this build's database without applying a schema. SQLite takes an
    /// absolute file path; PG takes a connection string.
    ///
    /// # Errors
    ///
    /// When the pool does not open.
    pub(crate) fn open(url: &str) -> error::Result<Self> {
        error::ensure!(
            !url.trim().is_empty(),
            InvalidArgument,
            "database connection must not be empty"
        );
        #[cfg(feature = "sqlite")]
        {
            let path = Path::new(url);
            error::ensure!(
                path.is_absolute(),
                InvalidArgument,
                "sqlite path must be absolute"
            );
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder)
                    .wrap(Kind::Unavailable)
                    .context("sqlite folder was not created")?;
            }
        }
        let size = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 16));
        let mut config = dsql::Config::new(url);
        config.max_size = size;
        #[cfg(feature = "sqlite")]
        {
            config.busy_timeout = BUSY_TIMEOUT;
            config.on_connect = Some(Arc::new(on_connect));
        }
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
            let occupied: Occupied = diesel::sql_query(dsql::choose!(
                [sqlite] => "SELECT EXISTS (SELECT 1 FROM sqlite_schema) AS value",
                [pg] => "
                SELECT EXISTS (
                    SELECT 1
                    FROM pg_catalog.pg_class AS relation
                    JOIN pg_catalog.pg_namespace AS namespace
                      ON namespace.oid = relation.relnamespace
                    WHERE namespace.nspname = current_schema()
                ) AS value",
            ))
            .get_result(tx)
            .await?;
            error::ensure!(
                !occupied.value,
                InvalidArgument,
                "database schema already contains relations; migration only initializes an empty schema"
            );
            tx.batch_execute(dsql::choose!(
                [sqlite] => include_str!("../init.lite.sql"),
                [pg] => include_str!("../init.pg.sql"),
            ))
            .await?;
            tx.batch_execute(dsql::choose!(
                [sqlite] => include_str!("../seed.lite.sql"),
                [pg] => include_str!("../seed.pg.sql"),
            ))
            .await?;
            Ok::<_, error::Error>(())
        })
        .await?;
        Ok(())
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

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use diesel::{prelude::*, sql_types::Text};

    #[derive(QueryableByName)]
    struct Sum {
        #[diesel(sql_type = Text)]
        sum: String,
    }

    /// The sum of `values` (a JSON list of texts) by `SUM_DECIMAL`.
    fn sum(values: &str) -> QueryResult<String> {
        let mut connection = SqliteConnection::establish(":memory:").unwrap();
        super::register(&mut connection)?;
        diesel::sql_query(
            "
            SELECT SUM_DECIMAL(value) AS sum
            FROM json_each(?1)",
        )
        .bind::<Text, _>(values)
        .get_result::<Sum>(&mut connection)
        .map(|row| row.sum)
    }

    #[test]
    fn sum_decimal_is_exact_and_null_on_a_bad_value() {
        assert_eq!(
            sum(r#"["18446744073709551616", "18446744073709551617"]"#).unwrap(),
            "36893488147419103233"
        );
        assert_eq!(sum("[]").unwrap(), "0");
        assert!(sum(r#"["1", "x"]"#).is_err());
    }
}
