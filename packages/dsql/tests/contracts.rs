//! Persistence contracts on real connections: `DSQL_TEST_DATABASE_URL` names a
//! test database where the user may create schemas; each test owns a private
//! schema, used by every connection it borrows. Cleanup is attempted after
//! failures and panics; unconfirmed creation is reported for manual inspection.

use std::{
    panic::AssertUnwindSafe,
    time::{Duration, Instant},
};

use decimal::Decimal;
use diesel::{
    QueryResult,
    result::Error,
    sql_types::{Nullable, Text},
};
use dsql::{Conn, InsertAll as _, Pool, Pooled, prelude::*, sql_types::Amount};
use futures_util::FutureExt as _;
use tokio::{sync::oneshot, task::JoinSet};

#[allow(missing_docs, reason = "diesel's generated fixture schema")]
mod schema {
    diesel::table! {
        entries (id) {
            id -> BigInt,
            number -> BigInt,
        }
    }

    diesel::table! {
        amounts (id) {
            id -> BigInt,
            amount -> Nullable<dsql::sql_types::Amount>,
        }
    }
}

use schema::{amounts, entries};

#[derive(Clone, Debug, Insertable, Queryable, Selectable, PartialEq)]
#[diesel(table_name = amounts)]
struct AmountRow {
    id: i64,
    amount: Option<Decimal>,
}

#[derive(Debug, QueryableByName)]
struct AmountValue {
    #[diesel(sql_type = Nullable<Amount>)]
    amount: Option<Decimal>,
}

#[derive(Clone)]
struct Database {
    pool: Pool,
    schema: String,
}

impl Database {
    async fn conn(&self) -> Pooled {
        let mut conn = self.pool.conn().await.expect("test connection");
        conn.batch_execute(&format!("SET search_path TO \"{}\"", self.schema))
            .await
            .expect("connection uses its test schema");
        conn
    }
}

/// One fixture for all connections in a test, with cleanup before any panic is
/// resumed. Fixtures exercise this package, not the application's full schema.
async fn database(size: usize, test: impl AsyncFnOnce(&Database) -> QueryResult<()>) {
    database_with(&format!("max_size={size}"), test).await;
}

/// [`database`], its URL carrying `parameters`.
async fn database_with(parameters: &str, test: impl AsyncFnOnce(&Database) -> QueryResult<()>) {
    let directory = tempfile::Builder::new()
        .prefix("dsql_")
        .tempdir()
        .expect("private test directory");
    let url = std::env::var("DSQL_TEST_DATABASE_URL")
        .expect("set DSQL_TEST_DATABASE_URL to a disposable PostgreSQL test database");
    let start = if url.contains('?') { '&' } else { '?' };
    let url = dsql::Url::parse(&format!("{url}{start}{parameters}")).expect("a URL");

    let schema = directory
        .path()
        .file_name()
        .expect("test directory name")
        .to_str()
        .expect("ASCII test directory")
        .to_owned();
    let admin_pool = Pool::from_url(url.clone()).await.expect("admin pool");
    let mut admin = admin_pool.conn().await.expect("admin connection");
    let db = Database {
        pool: Pool::from_url(url).await.expect("test pool"),
        schema,
    };
    let create_sql = format!("CREATE SCHEMA \"{}\"", db.schema);
    // Keep CREATE alive if the test deadline cancels its waiter before the reply.
    let mut create_schema = Box::pin(admin.batch_execute(&create_sql));
    let mut created_schema = None;
    let run = async {
        {
            let result = create_schema.as_mut().await;
            created_schema = Some(result.is_ok());
            result.inspect_err(|error| {
                eprintln!(
                    "CREATE SCHEMA {} failed; inspect for a possible orphan if unconfirmed: {error}",
                    db.schema
                );
            })?;
        }
        let mut conn = db.conn().await;
        conn.batch_execute(
            "CREATE TABLE entries (id BIGINT PRIMARY KEY, number BIGINT NOT NULL);
             INSERT INTO entries (id, number) VALUES (1, 10);",
        )
        .await?;
        {
            conn.batch_execute(
                "CREATE DOMAIN monetary AS numeric;
                 CREATE AGGREGATE SUM_DECIMAL(numeric)
                     (SFUNC = numeric_add, STYPE = numeric, INITCOND = '0');
                 CREATE TABLE amounts (id BIGINT PRIMARY KEY, amount monetary)",
            )
            .await?;
        }
        drop(conn);
        test(&db).await
    };

    let outcome = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(15), run))
        .catch_unwind()
        .await;
    let schema = db.schema.clone();
    drop(db);
    let cleanup_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let created_schema = match created_schema {
        Some(created) => created,
        None => match tokio::time::timeout_at(cleanup_deadline, create_schema.as_mut()).await {
            Ok(Ok(())) => true,
            result => panic!("CREATE SCHEMA {schema} is unconfirmed; possible orphan: {result:?}"),
        },
    };
    drop(create_schema);
    if created_schema {
        let cleanup = format!("cleanup of schema {schema}; inspect for a possible orphan");
        tokio::time::timeout_at(
            cleanup_deadline,
            admin.batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE")),
        )
        .await
        .expect(&cleanup)
        .expect(&cleanup);
    }
    drop(directory);
    match outcome {
        Ok(result) => result.expect("test timed out").expect("database operation"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

async fn number(conn: &mut Conn) -> QueryResult<i64> {
    entries::table
        .find(1_i64)
        .select(entries::number)
        .first(conn)
        .await
}

async fn set_number(conn: &mut Conn, value: i64) -> QueryResult<()> {
    diesel::update(entries::table.find(1_i64))
        .set(entries::number.eq(value))
        .execute(conn)
        .await
        .map(drop)
}

#[tokio::test]
async fn a_raw_query_binds_placeholders_by_number() {
    #[derive(diesel::QueryableByName)]
    struct Pair {
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        first: i64,
        #[diesel(sql_type = diesel::sql_types::BigInt)]
        second: i64,
    }
    database(1, async |db| {
        let mut conn = db.conn().await;
        for (sql, pair) in [
            ("SELECT $1 AS first, $2 AS second", (7, 9)),
            ("SELECT $2 AS first, $1 + $1 AS second", (9, 14)),
        ] {
            let row: Pair = diesel::sql_query(sql)
                .bind::<diesel::sql_types::BigInt, _>(7)
                .bind::<diesel::sql_types::BigInt, _>(9)
                .get_result(&mut conn)
                .await?;
            assert_eq!((row.first, row.second), pair);
        }
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn commits_and_rollbacks_are_visible_from_another_connection() {
    database(2, async |db| {
        let mut writer = db.conn().await;
        let mut reader = db.conn().await;
        dsql::begin(&mut writer, async |tx| set_number(tx, 11).await).await?;
        assert_eq!(number(&mut reader).await?, 11);

        let rollback = dsql::begin(&mut writer, async |tx| {
            set_number(tx, 90).await?;
            Err::<(), _>(Error::RollbackTransaction)
        })
        .await;
        assert!(matches!(rollback, Err(Error::RollbackTransaction)));
        assert_eq!(number(&mut reader).await?, 11);

        let failed = dsql::begin(&mut writer, async |tx| {
            set_number(tx, 99).await?;
            diesel::insert_into(entries::table)
                .values((entries::id.eq(1_i64), entries::number.eq(0_i64)))
                .execute(tx)
                .await?;
            Ok(())
        })
        .await;
        assert!(matches!(
            failed,
            Err(Error::DatabaseError(
                diesel::result::DatabaseErrorKind::UniqueViolation,
                _
            ))
        ));
        assert!(!dsql::in_transaction(&mut writer)?);
        assert_eq!(number(&mut reader).await?, 11);
        dsql::begin(&mut writer, async |tx| set_number(tx, 12).await).await?;
        assert_eq!(number(&mut reader).await?, 12);
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn nested_calls_belong_to_the_outer_transaction() {
    database(2, async |db| {
        let mut conn = db.conn().await;
        let mut observer = db.conn().await;
        conn.batch_execute("SET default_transaction_isolation TO 'repeatable read'")
            .await?;
        let result = dsql::begin(&mut conn, async |tx| {
            let inner = dsql::begin(tx, async |tx| {
                set_number(tx, 20).await?;
                Err::<(), _>(Error::RollbackTransaction)
            })
            .await;
            assert!(matches!(inner, Err(Error::RollbackTransaction)));
            // No savepoint: handling an application error does not undo the write.
            dsql::read(tx, async |tx| {
                assert!(dsql::in_transaction(tx)?);
                assert_eq!(number(tx).await?, 20);
                {
                    #[derive(QueryableByName)]
                    struct Isolation {
                        #[diesel(sql_type = Text)]
                        transaction_isolation: String,
                    }
                    let isolation: Isolation = diesel::sql_query("SHOW transaction_isolation")
                        .get_result(tx)
                        .await?;
                    assert_eq!(isolation.transaction_isolation, "read committed");
                }
                Ok::<_, Error>(())
            })
            .await?;
            assert_eq!(number(&mut observer).await?, 10);
            Err::<(), _>(Error::RollbackTransaction)
        })
        .await;
        assert!(matches!(result, Err(Error::RollbackTransaction)));
        assert_eq!(number(&mut observer).await?, 10);
        assert!(!dsql::in_transaction(&mut conn)?);
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn reads_keep_one_snapshot_until_the_transaction_ends() {
    database(2, async |db| {
        let mut reader = db.conn().await;
        let mut writer = db.conn().await;
        dsql::read(&mut reader, async |tx| {
            assert_eq!(number(tx).await?, 10);
            dsql::begin(&mut writer, async |tx| set_number(tx, 11).await).await?;
            assert_eq!(number(tx).await?, 10);
            Ok::<_, Error>(())
        })
        .await?;
        assert_eq!(
            dsql::read(&mut reader, async |tx| number(tx).await).await?,
            11
        );
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn cancelled_writes_do_not_contaminate_the_next_pool_borrower() {
    database(1, async |db| {
        let db_for_task = db.clone();
        let (written, ready) = oneshot::channel();
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut conn = db_for_task.conn().await;
            dsql::begin(&mut conn, async |tx| {
                set_number(tx, 90).await?;
                written.send(()).expect("test still waiting");
                std::future::pending::<QueryResult<()>>().await
            })
            .await
        });
        ready.await.expect("write executed before cancellation");
        tasks.abort_all();
        let result = tasks.join_next().await.expect("writer task");
        assert!(result.expect_err("writer was cancelled").is_cancelled());

        let mut conn = db.conn().await;
        assert!(!dsql::in_transaction(&mut conn)?);
        assert_eq!(number(&mut conn).await?, 10);
        dsql::begin(&mut conn, async |tx| set_number(tx, 11).await).await?;
        assert_eq!(number(&mut conn).await?, 11);
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn monetary_values_round_trip_and_sum_without_rounding() {
    database(1, async |db| {
        let mut conn = db.conn().await;
        let empty: Decimal = amounts::table
            .select(dsql::sum_decimal(amounts::amount))
            .get_result(&mut conn)
            .await?;
        assert_eq!(empty, Decimal::zero());
        let values = [
            Some("0"),
            Some("1.500"),
            Some("18446744073709551617"),
            Some("0.000000000000000001"),
            Some("-0.00000001"),
            Some("115792089237316195423570985008687907853269984665640564039457584007913129639935"),
            Some("-115792089237316195423570985008687907853269984665640564039457584007913129639935"),
            None,
        ];
        let expected: Vec<_> = values
            .into_iter()
            .enumerate()
            .map(|(id, amount)| AmountRow {
                id: i64::try_from(id).expect("small fixture"),
                amount: amount.map(|amount| amount.parse().expect("exact fixture value")),
            })
            .collect();
        dsql::begin(&mut conn, async |tx| {
            amounts::table.insert_all(tx, expected.clone()).await
        })
        .await?;
        let actual: Vec<AmountRow> = amounts::table
            .order(amounts::id)
            .select(AmountRow::as_select())
            .load(&mut conn)
            .await?;
        assert_eq!(actual, expected);
        let total: Decimal = amounts::table
            .select(dsql::sum_decimal(amounts::amount))
            .get_result(&mut conn)
            .await?;
        assert_eq!(
            total,
            "18446744073709551618.499999990000000001"
                .parse::<Decimal>()
                .expect("independently specified sum")
        );
        let nulls: Decimal = amounts::table
            .filter(amounts::amount.is_null())
            .select(dsql::sum_decimal(amounts::amount))
            .get_result(&mut conn)
            .await?;
        assert_eq!(nulls, Decimal::zero());
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn invalid_or_oversized_database_amounts_fail_to_decode() {
    database(1, async |db| {
        let mut conn = db.conn().await;
        let oversized = format!("1{}", "0".repeat(Decimal::MAX_LEN));
        for value in ["NaN", "Infinity", "-Infinity", &oversized] {
            let result = diesel::sql_query("SELECT CAST($1 AS monetary) AS amount")
                .bind::<Text, _>(value)
                .get_result::<AmountValue>(&mut conn)
                .await
                .map(|row| row.amount);
            assert!(
                matches!(result, Err(Error::DeserializationError(_))),
                "must reject {value}, got {result:?}"
            );
        }
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn top_level_reads_reject_writes() {
    database(1, async |db| {
        let mut conn = db.conn().await;
        let result = dsql::read(&mut conn, async |tx| set_number(tx, 90).await).await;
        assert!(matches!(
            result,
            Err(Error::DatabaseError(
                diesel::result::DatabaseErrorKind::ReadOnlyTransaction,
                _
            ))
        ));
        assert!(!dsql::in_transaction(&mut conn)?);
        assert_eq!(number(&mut conn).await?, 10);
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn a_free_connection_is_waited_for_as_long_as_the_url_says() {
    database_with("max_size=1&wait_timeout_ms=300", async |db| {
        let held = db.conn().await;
        let asked = Instant::now();
        let error = db.pool.conn().await.err().expect("none is free");
        assert_eq!(error.kind, error::Kind::Unavailable);
        let waited = asked.elapsed();
        assert!(
            (Duration::from_millis(250)..Duration::from_secs(3)).contains(&waited),
            "{waited:?}"
        );
        drop(held);
        let _again = db.pool.conn().await.expect("given back");
        Ok(())
    })
    .await;
}
