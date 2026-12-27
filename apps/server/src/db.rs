//! The database as one bounded pool ([`Db`], over `dsql`), opened by its URL;
//! and executing the schema. It knows no model, no schema and no queue;
//! anything may use it.
//!
//! Code takes a connection ([`Db::conn`]) and runs `dsql`'s transactions on
//! it. The schema is created by `hashinbox migration` ([`Db::migrate`]), never by
//! opening.

use dsql::prelude::SimpleAsyncConnection as _;
use error::Context as _;

/// The schema and its starting rows.
const SCHEMA: &str = include_str!("../init.sql");

diesel::define_sql_function! {
    /// `COALESCE(a, b)`: `a`, or `b` when `a` is NULL. Built in.
    #[sql_name = "COALESCE"]
    fn coalesce<T: diesel::sql_types::SingleValue>(a: diesel::sql_types::Nullable<T>, b: T) -> T;
}

/// The database's bounded pool. Clones share the pool.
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
    /// Opens the database `url`, its schema already there; an embedded Postgres
    /// is started ([`Db::close`] stops it).
    ///
    /// # Errors
    ///
    /// When `url` is not a Postgres database's, or the pool does not open.
    pub(crate) async fn open(url: dsql::Url) -> error::Result<Self> {
        let pool = dsql::Pool::from_url(url)
            .await
            .context("the database did not open")?;
        Ok(Self { pool })
    }

    /// Opens the database `url` and creates the schema and its starting rows
    /// (`apps/server/init.sql`) in one write, logged `app.db.created`.
    ///
    /// # Errors
    ///
    /// [`Db::open`]'s, or when the schema does not apply: it is already there.
    pub(crate) async fn migrate(url: dsql::Url) -> error::Result<Self> {
        let place = url.to_string();
        let db = Self::open(url).await?;
        let mut conn = db.conn().await?;
        dsql::begin(&mut conn, async |tx| tx.batch_execute(SCHEMA).await)
            .await
            .context("the schema was not created")?;
        drop(conn);
        tracing::info!(target: crate::events::APP_DB_CREATED, path = %place);
        Ok(db)
    }

    /// Closes the pool, for every clone, and stops an embedded Postgres.
    ///
    /// # Errors
    ///
    /// When that does not stop.
    pub(crate) async fn close(&self) -> error::Result<()> {
        self.pool.close().await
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
            .context("the database could not lend a connection")
    }
}

#[cfg(test)]
mod tests {
    use diesel::{
        dsl::sql,
        sql_types::{BigInt, Bool, Integer, Text},
    };
    use dsql::prelude::RunQueryDsl as _;

    /// The schema is created once: again, it fails and what is kept stays.
    #[tokio::test]
    async fn a_second_migration_fails_and_changes_nothing() {
        let (_stores, db, directory) = crate::tests::support::db::seeded().await;
        let url = || crate::tests::support::db::url(&directory);
        let count = async || {
            let mut conn = db.conn().await.unwrap();
            let networks = sql::<BigInt>("(SELECT COUNT(*) FROM network)");
            let found: i64 = diesel::select(networks)
                .get_result(&mut conn)
                .await
                .unwrap();
            found
        };
        let before = count().await;
        assert!(before > 0);
        assert!(super::Db::migrate(url()).await.is_err());
        assert_eq!(count().await, before);
    }

    /// The schema's `CONFLICTS` and `BLOCKS` answer as the `tasks` rules they
    /// stand for.
    #[tokio::test]
    async fn the_queue_rules_in_sql_are_the_tasks_rules() {
        let (db, _directory) = crate::tests::support::db::fresh().await;
        let mut conn = db.conn().await.unwrap();
        let topics = [
            "a", "a.b", "a.b.c", "a.bc", "ab", "b", "", ".", "a.", ".a", "a..b",
        ];
        for (a, b) in topics
            .iter()
            .flat_map(|a| topics.iter().map(move |b| (a, b)))
        {
            let asked = sql::<Bool>("CONFLICTS(")
                .bind::<Text, _>(a)
                .sql(", ")
                .bind::<Text, _>(b)
                .sql(")");
            let answer: bool = diesel::select(asked).get_result(&mut conn).await.unwrap();
            let rule = tasks::Topic::parse(a)
                .zip(tasks::Topic::parse(b))
                .is_some_and(|(a, b)| a.conflicts(&b));
            assert_eq!(answer, rule, "{a:?} and {b:?}");
        }
        let now = 5;
        for (id, status, run_at, attempts, job) in (1..=3_i64).flat_map(|id| {
            (0..=5).flat_map(move |status| {
                [0, now, 9].into_iter().flat_map(move |run_at| {
                    (0..=1).flat_map(move |attempts| {
                        (1..=3_i64).map(move |job| (id, status, run_at, attempts, job))
                    })
                })
            })
        }) {
            let asked = sql::<Bool>("BLOCKS(")
                .bind::<BigInt, _>(id)
                .sql(", ")
                .bind::<Integer, _>(status)
                .sql(", ")
                .bind::<BigInt, _>(run_at)
                .sql(", ")
                .bind::<Integer, _>(attempts)
                .sql(", ")
                .bind::<BigInt, _>(job)
                .sql(", ")
                .bind::<BigInt, _>(now)
                .sql(")");
            let answer: bool = diesel::select(asked).get_result(&mut conn).await.unwrap();
            let rule = tasks::blocks(
                tasks::Id(id.unsigned_abs()),
                crate::models::task::status_of(status),
                run_at.unsigned_abs(),
                attempts.unsigned_abs(),
                tasks::Id(job.unsigned_abs()),
                now.unsigned_abs(),
            );
            assert_eq!(answer, rule, "{id} {status} {run_at} {attempts} {job}");
        }
    }
}
