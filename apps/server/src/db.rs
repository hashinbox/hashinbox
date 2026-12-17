//! The one SQLite file as one bounded pool ([`Db`], over `dsql`): the
//! pragmas and SQL functions every connection has, and executing schemas.
//! It owns the schema version and upgrades of the server's file.
//!
//! Code takes a connection ([`Db::conn`]) and runs `dsql`'s transactions on
//! it. [`Db::open_or_create`] installs the current schema or upgrades an
//! existing file before lending any connections.

use std::{path::Path, sync::Arc, time::Duration};

use diesel::{QueryResult, QueryableByName, SqliteConnection, connection::SimpleConnection as _};
use error::{Context as _, Kind, Wrap as _};

/// Version zero is the original unversioned schema. Append one SQL script
/// per version, in order. New databases start with the latest `init.sql`.
const MIGRATIONS: &[&str] = &[include_str!("../migrations/001_network_index.sql")];

/// How long a statement waits for another connection's lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The server's own setup of every connection, after `dsql`'s
/// (`busy_timeout`, WAL, foreign keys): its pragmas and SQL functions.
fn on_connect(connection: &mut SqliteConnection) -> QueryResult<()> {
    connection.batch_execute("PRAGMA synchronous = FULL; PRAGMA temp_store = MEMORY;")?;
    register(connection)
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

/// The one SQLite file's bounded pool. Clones share the pool.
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
    /// rows ([`Db::migrate`]), logged `app.db.created`. Existing files only
    /// receive the upgrades missing from their SQLite user version.
    ///
    /// # Errors
    ///
    /// When the path is relative, the file is not readable, its folder is
    /// not created, the pool does not open or the schema does not apply.
    pub(crate) async fn open_or_create(path: &Path) -> error::Result<Self> {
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
        let db = Self::open(path)?;
        if db.migrate(MIGRATIONS).await? {
            tracing::info!(target: crate::events::APP_DB_CREATED, path = %path.display());
        }
        Ok(db)
    }

    /// Opens or creates the SQLite file at `path`; applies no schema.
    ///
    /// # Errors
    ///
    /// When the pool does not open.
    fn open(path: &Path) -> error::Result<Self> {
        let url = path.to_str().context("sqlite path is not UTF-8")?;
        let size = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 16));
        let mut config = dsql::Config::new(url);
        config.max_size = size;
        config.busy_timeout = BUSY_TIMEOUT;
        config.on_connect = Some(Arc::new(on_connect));
        let pool = dsql::Pool::open(config).context("sqlite pool did not open")?;
        Ok(Self { pool })
    }

    /// Determine whether to seed or upgrade under the same write lock as
    /// the schema change. A failed upgrade rolls back the version too.
    /// Returns whether this call created the schema.
    async fn migrate(&self, migrations: &[&str]) -> error::Result<bool> {
        use dsql::prelude::{RunQueryDsl as _, SimpleAsyncConnection as _};

        #[derive(QueryableByName)]
        struct State {
            #[diesel(sql_type = diesel::sql_types::Integer)]
            user_version: i32,
            #[diesel(sql_type = diesel::sql_types::Bool)]
            empty: bool,
            #[diesel(sql_type = diesel::sql_types::Bool)]
            legacy: bool,
        }

        let mut conn = self.conn().await?;
        dsql::begin(&mut conn, async |tx| {
            let state = diesel::sql_query(
                "SELECT user_version,
                        NOT EXISTS (SELECT 1 FROM sqlite_schema) AS empty,
                        (SELECT count(*) = 4 FROM sqlite_schema
                         WHERE type = 'table' AND name IN
                         ('network', 'network_index', 'wallet_index', 'transaction_index'))
                        AND (SELECT count(*) = 9 AND count(*) FILTER
                             (WHERE name = 'confirmed' AND [notnull] = 1) = 1
                             FROM pragma_table_info('network_index')) AS legacy
                 FROM pragma_user_version",
            )
            .get_result::<State>(tx)
            .await?;
            let version = state.user_version;
            let Some(pending) = usize::try_from(version)
                .ok()
                .and_then(|i| migrations.get(i..))
            else {
                error::bail!(FailedPrecondition, "unsupported database version {version}");
            };

            if state.empty {
                tx.batch_execute(include_str!("../init.sql")).await?;
                tx.batch_execute(include_str!("../seed.sql")).await?;
            } else {
                error::ensure!(
                    version != 0 || state.legacy,
                    FailedPrecondition,
                    "unrecognized unversioned database"
                );
                for sql in pending {
                    tx.batch_execute(sql).await?;
                }
            }
            if !pending.is_empty() {
                tx.batch_execute(&format!("PRAGMA user_version = {}", migrations.len()))
                    .await?;
            }
            Ok(state.empty)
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
            .context("sqlite could not lend a connection")
    }
}

#[cfg(test)]
mod tests {
    use diesel::{QueryResult, QueryableByName, SqliteConnection, sql_types::Text};
    use dsql::prelude::SimpleAsyncConnection as _;

    #[derive(QueryableByName)]
    struct Sum {
        #[diesel(sql_type = Text)]
        sum: String,
    }

    /// The sum of `values` (a JSON list of texts) by `SUM_DECIMAL`.
    fn sum(values: &str) -> QueryResult<String> {
        use diesel::{Connection as _, RunQueryDsl as _};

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

    const ORIGINAL: &str = include_str!("../tests/fixtures/schema_v0.sql");

    /// Compare the stored definitions, including constraints, views, indexes
    /// and triggers, independently of the order in which they were created.
    async fn schema(db: &super::Db) -> Vec<String> {
        use dsql::prelude::RunQueryDsl as _;

        #[derive(QueryableByName)]
        struct Definition {
            #[diesel(sql_type = Text)]
            sql: String,
        }

        diesel::sql_query("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type, name")
            .load::<Definition>(&mut *db.conn().await.unwrap())
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.sql)
            .collect()
    }

    #[tokio::test]
    async fn upgrading_from_version_zero_matches_a_fresh_schema() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("old.db");
        let old = super::Db::open(&path).unwrap();
        old.conn()
            .await
            .unwrap()
            .batch_execute(ORIGINAL)
            .await
            .unwrap();
        drop(old);

        let upgraded = super::Db::open_or_create(&path).await.unwrap();
        let fresh = super::Db::open_or_create(&directory.path().join("new.db"))
            .await
            .unwrap();
        assert_eq!(schema(&upgraded).await, schema(&fresh).await);
        assert!(!upgraded.migrate(super::MIGRATIONS).await.unwrap());
    }

    #[tokio::test]
    async fn an_unrelated_unversioned_file_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let db = super::Db::open(&directory.path().join("other.db")).unwrap();
        db.conn()
            .await
            .unwrap()
            .batch_execute("CREATE TABLE network (id INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        let before = schema(&db).await;
        let err = db.migrate(&["DROP TABLE network"]).await.unwrap_err();
        assert_eq!(err.kind, error::Kind::FailedPrecondition);
        assert_eq!(schema(&db).await, before);
        assert!(db.migrate(&["DROP TABLE network"]).await.is_err());
    }

    #[tokio::test]
    async fn a_fresh_file_skips_old_scripts_and_refuses_a_downgrade() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new.db");
        let db = super::Db::open(&path).unwrap();
        let scripts = ["DROP TABLE absent"];
        assert!(db.migrate(&scripts).await.unwrap());
        drop(db);

        let reopened = super::Db::open(&path).unwrap();
        let err = reopened.migrate(&[]).await.unwrap_err();
        assert_eq!(err.kind, error::Kind::FailedPrecondition);
        assert!(!reopened.migrate(&scripts).await.unwrap());
    }

    #[tokio::test]
    async fn upgrades_run_once_in_order_and_roll_back_together() {
        use dsql::prelude::RunQueryDsl as _;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("existing.db");
        let db = super::Db::open(&path).unwrap();
        let mut conn = db.conn().await.unwrap();
        conn.batch_execute(ORIGINAL).await.unwrap();
        conn.batch_execute(
            "INSERT INTO network (chain, network, testnet, enabled, block_time_ms, confirmations)
             VALUES ('ethereum', 'mainnet', 0, 1, 12000, 2);
             INSERT INTO network_index VALUES ('ethereum', 'mainnet', 100, 98, 96, 42, 7, 2, 1);",
        )
        .await
        .unwrap();

        drop(conn);
        let before = schema(&db).await;
        let first = super::MIGRATIONS[0];
        let second = "CREATE TABLE copy AS SELECT confirmed FROM network_index;";
        let duplicate = "CREATE TABLE copy (id INTEGER);";
        assert!(db.migrate(&[first, second, duplicate]).await.is_err());
        drop(db);

        // Retry from the unversioned table. Its heights and counters survive.
        let db = super::Db::open(&path).unwrap();
        assert_eq!(schema(&db).await, before);
        assert!(!db.migrate(&[first]).await.unwrap());
        assert!(!db.migrate(&[first, second]).await.unwrap());
        assert!(!db.migrate(&[first, second]).await.unwrap());

        let rows = diesel::sql_query(
            "UPDATE network_index SET confirmed = NULL
             WHERE chain = 'ethereum' AND network = 'mainnet' AND tip = 100
             AND confirmed = 98 AND indexed = 96 AND checked_at = 42
             AND blocks = 7 AND reorgs = 2 AND failures = 1",
        )
        .execute(&mut *db.conn().await.unwrap())
        .await
        .unwrap();
        assert_eq!(rows, 1);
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
