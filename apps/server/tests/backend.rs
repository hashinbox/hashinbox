//! The initial shared application models. PG requires
//! `HASHINBOX_TEST_DATABASE_URL` to a disposable database with CREATE SCHEMA privileges.

#[path = "business.rs"]
mod business;
#[path = "transaction_reads.rs"]
mod transaction_reads;

use std::panic::AssertUnwindSafe;

use clap::Parser as _;
use diesel::{
    IntoSql as _,
    result::Error,
    sql_types::{BigInt, Text},
};
use dsql::prelude::*;
use futures_util::FutureExt as _;
use serde_json::json;

use crate::{
    config::{AnyError, Cli},
    db::{Db, Storage},
    models::{Json, block::BlockId, market, setting},
};

/// Every connection, including reopened application pools, sees only this test's schema.
async fn with_database_url(test: impl AsyncFnOnce(&str) -> Result<(), AnyError>) {
    let directory = tempfile::Builder::new()
        .prefix("hib_")
        .tempdir()
        .expect("private test directory");
    #[cfg(feature = "sqlite")]
    let url = directory.path().join("test.db").display().to_string();

    #[cfg(feature = "pg")]
    let (url, mut admin, schema) = {
        let base =
            std::env::var("HASHINBOX_TEST_DATABASE_URL").expect("disposable PG database URL");
        let admin = Db::open_pool(&Storage { db: base.clone() }).expect("admin pool");
        let mut admin = admin.conn().await.expect("schema admin connection");
        let schema = directory
            .path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(
            schema
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        );
        admin
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .expect("create private test schema");
        let url = if base.starts_with("postgres://") || base.starts_with("postgresql://") {
            let sep = if base.contains('?') { '&' } else { '?' };
            format!("{base}{sep}options=-csearch_path%3D{schema}")
        } else {
            format!("{base} options='-csearch_path={schema}'")
        };
        (url, admin, schema)
    };

    let result = AssertUnwindSafe(test(&url)).catch_unwind().await;
    #[cfg(feature = "pg")]
    admin
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .expect("drop private test schema");
    match result {
        Ok(result) => result.expect("application model operations"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// A freshly migrated application database, private to this test.
pub(crate) async fn with_db(test: impl AsyncFnOnce(&Db)) {
    with_database_url(async |url| {
        let db = Db::open_pool(&Storage { db: url.into() })?;
        db.migrate().await?;
        test(&db).await;
        Ok(())
    })
    .await;
}

#[cfg(feature = "pg")]
pub(crate) async fn pg_pid(conn: &mut dsql::Conn) -> i32 {
    diesel::select(diesel::dsl::sql::<diesel::sql_types::Integer>(
        "pg_backend_pid()",
    ))
    .get_result(conn)
    .await
    .unwrap()
}

/// Wait until PG reports this physical connection is blocking `contender_pid`.
#[cfg(feature = "pg")]
pub(crate) async fn wait_for_waiter(holder: &mut dsql::Conn, contender_pid: i32) {
    #[derive(diesel::QueryableByName)]
    struct Blocked {
        #[diesel(sql_type = diesel::sql_types::Bool)]
        yes: bool,
    }
    tokio::time::timeout(std::time::Duration::from_secs(4), async {
        loop {
            if diesel::sql_query("SELECT pg_backend_pid() = ANY(pg_blocking_pids($1)) AS yes")
                .bind::<diesel::sql_types::Integer, _>(contender_pid)
                .get_result::<Blocked>(holder)
                .await
                .unwrap()
                .yes
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("contender must reach the held database lock");
}

#[derive(QueryableByName)]
struct Marker {
    #[diesel(sql_type = Text)]
    value: String,
}

#[derive(QueryableByName)]
struct Count {
    #[diesel(sql_type = BigInt)]
    value: i64,
}

#[tokio::test]
async fn initialization_and_selected_models_use_the_application_database() {
    with_database_url(async |url| {
        let storage = Storage { db: url.into() };
        let empty = Db::open_pool(&storage).expect("empty application database");
        let mut conn = empty.conn().await.expect("empty database connection");
        conn.batch_execute(
            "CREATE VIEW hashinbox_initialization_sentinel AS SELECT 'kept' AS marker;",
        )
        .await
        .expect("create pre-existing view");
        drop(conn);

        let cli = Cli::try_parse_from(["hashinbox", "migration", "--db", url])
            .expect("migration arguments");
        let rejected = crate::run(cli).await;
        let mut conn = empty.conn().await.expect("sentinel connection");
        let marker =
            diesel::sql_query("SELECT marker AS value FROM hashinbox_initialization_sentinel")
                .get_result::<Marker>(&mut conn)
                .await
                .expect("pre-existing view remains")
                .value;
        let tables = diesel::sql_query(dsql::choose!(
            [sqlite] => "SELECT COUNT(*) AS value FROM sqlite_schema WHERE type = 'table'",
            [pg] => "
        SELECT COUNT(*) AS value
        FROM pg_catalog.pg_class AS relation
        JOIN pg_catalog.pg_namespace AS namespace
          ON namespace.oid = relation.relnamespace
        WHERE namespace.nspname = current_schema()
          AND relation.relkind IN ('r', 'p')",
        ))
        .get_result::<Count>(&mut conn)
        .await
        .expect("count application tables")
        .value;
        conn.batch_execute("DROP VIEW hashinbox_initialization_sentinel;")
            .await
            .expect("drop pre-existing view");
        drop(conn);
        drop(empty);

        let rejection = rejected.expect_err("migration rejects a pre-existing view");
        assert!(
            rejection
                .to_string()
                .contains("schema already contains relations")
        );
        assert_eq!(marker, "kept");
        assert_eq!(tables, 0);

        let cli = Cli::try_parse_from(["hashinbox", "migration", "--db", url])
            .expect("migration arguments");
        crate::run(cli)
            .await
            .expect("initialize the empty database");
        let db = Db::open(&storage).await.expect("application database");

        let mut writer = db.conn().await?;
        let mut reader = db.conn().await?;
        assert_eq!(setting::instance(&mut reader).await?, "hashinbox");
        assert_eq!(
            market::db::find_feeds(&mut reader).await?,
            vec!["binance", "bitstamp", "coinbase", "coingecko", "kraken"]
        );

        let at = 2_147_483_648_123_i64;
        for (offset, name) in [(0, "Server \"α\""), (1, "Server \"β\"")] {
            let value = setting::writable("instance", json!(name))?;
            value.validate()?;
            let value = value.stored().await?;
            dsql::begin(&mut writer, async |tx| {
                setting::write(tx, &value, at + offset).await
            })
            .await?;
            assert_eq!(setting::instance(&mut reader).await?, name);
        }
        let settings = setting::db::find_all(&mut reader).await?;
        assert_eq!(settings.len(), 1);
        assert_eq!(
            settings["instance"],
            (json!("Server \"β\"").to_string(), at + 1)
        );
        assert_eq!(
            setting::public(&mut reader).await?["instance"],
            json!("Server \"β\"")
        );

        assert_eq!(
            dsql::begin(&mut writer, async |tx| {
                market::db::update_feed(tx, "kraken", false, at).await
            })
            .await?,
            1
        );
        assert_eq!(
            dsql::begin(&mut writer, async |tx| {
                market::db::update_feed(tx, "missing", false, at).await
            })
            .await?,
            0
        );
        let kraken = market::db::get(&mut reader, "kraken").await?;
        assert!(!kraken.feed);
        assert_eq!(kraken.updated_at, at);
        assert_eq!(
            market::db::find_feeds(&mut reader).await?,
            vec!["binance", "bitstamp", "coinbase", "coingecko"]
        );

        let rollback = dsql::begin(&mut writer, async |tx| {
            setting::db::upsert(tx, "instance", "\"rolled back\"", true, at + 2).await?;
            market::db::update_feed(tx, "kraken", true, at + 2).await?;
            Err::<(), _>(Error::RollbackTransaction)
        })
        .await;
        assert!(matches!(rollback, Err(Error::RollbackTransaction)));
        assert_eq!(setting::instance(&mut reader).await?, "Server \"β\"");
        assert!(!market::db::get(&mut reader, "kraken").await?.feed);

        let repeated = Cli::try_parse_from(["hashinbox", "migration", "--db", url])?;
        assert!(crate::run(repeated).await.is_err());
        let reopened = Db::open(&storage).await?;
        let mut conn = reopened.conn().await?;
        assert_eq!(setting::instance(&mut conn).await?, "Server \"β\"");
        assert!(!market::db::get(&mut conn, "kraken").await?.feed);

        assert!(
            dsql::begin(&mut writer, async |tx| setting::db::delete(tx, "instance")
                .await)
            .await?
        );
        assert!(
            !dsql::begin(&mut writer, async |tx| setting::db::delete(tx, "instance")
                .await)
            .await?
        );
        assert_eq!(setting::instance(&mut reader).await?, "hashinbox");
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn ids_and_json_keep_their_text_representation() {
    with_database_url(async |url| {
        let storage = Storage { db: url.into() };
        let db = Db::open_pool(&storage)?;
        let mut conn = db.conn().await?;
        let id = BlockId::parse("test.net.00a1")?;
        let decoded: BlockId = diesel::select((&id).into_sql::<Text>())
            .get_result(&mut conn)
            .await?;
        assert_eq!(decoded, id);
        assert_eq!(serde_json::to_value(&decoded)?, json!("test.net.00a1"));

        let value = Json(json!({"label": "a \"quoted\" α", "values": [1, null, true]}));
        let decoded: Json<serde_json::Value> = diesel::select((&value).into_sql::<Text>())
            .get_result(&mut conn)
            .await?;
        assert_eq!(decoded, value);
        assert_eq!(serde_json::to_value(&decoded)?, value.0);

        let invalid = diesel::select("not-an-id".into_sql::<Text>())
            .get_result::<BlockId>(&mut conn)
            .await;
        assert!(matches!(invalid, Err(Error::DeserializationError(_))));
        Ok(())
    })
    .await;
}

#[cfg(feature = "pg")]
#[tokio::test]
async fn pg_serve_is_rejected_before_opening_a_database() {
    let cli = Cli::try_parse_from(["hashinbox", "serve", "--db", "invalid connection"])
        .expect("serve arguments");
    let error = crate::run(cli).await.expect_err("serve is not ported yet");
    assert!(error.to_string().contains("not serve"));
}

#[tokio::test]
async fn candle_upsert_reopens_with_exact_prices_and_string_api() {
    use crate::models::{
        market::Quote,
        market_candle_1h::{MarketCandle1h, db as candles},
    };

    with_database_url(async |url| {
        let storage = Storage { db: url.into() };
        let db = Db::open_pool(&storage)?;
        db.migrate().await?;
        let mut writer = db.conn().await?;
        let mut reader = db.conn().await?;
        let mut quote = Quote {
            market: "kraken",
            asset: "BTC".to_owned(),
            usd: "1.50".parse()?,
            at: 3_600_001,
        };
        let mut row = MarketCandle1h::open(&quote);
        candles::upsert(&mut writer, std::slice::from_ref(&row)).await?;
        assert_eq!(candles::find_of_hour(&mut reader, 3600).await?[0], row);

        let large = "18446744073709551616.0000000000000000000000000000000000000001";
        let small = "0.0000000000000000000000000000000000000001";
        for price in [large, small] {
            quote.usd = price.parse()?;
            quote.at += 1;
            row.add(&quote);
        }
        candles::upsert(&mut writer, std::slice::from_ref(&row)).await?;
        drop((writer, reader, db));

        let reopened = Db::open(&storage).await?;
        let mut conn = reopened.conn().await?;
        let rows = candles::find_of_market(&mut conn, "kraken", "BTC", 3600).await?;
        assert_eq!(rows.len(), 1, "same market, asset and hour was updated");
        assert_eq!(rows[0], row);
        let payload = serde_json::to_value(&rows[0])?;
        let api = serde_json::to_value(crate::api::openapi())?;
        let properties = &api["components"]["schemas"]["MarketCandle1h"]["properties"];
        for (field, text) in [
            ("open", "1.5"),
            ("high", large),
            ("low", small),
            ("close", small),
        ] {
            assert_eq!(payload[field], text);
            assert_eq!(properties[field]["type"], "string");
        }

        #[cfg(feature = "sqlite")]
        {
            conn.batch_execute("UPDATE market_candle_1h SET high = 'bad'")
                .await?;
            assert!(matches!(
                candles::find_of_hour(&mut conn, 3600).await,
                Err(Error::DeserializationError(_))
            ));
        }
        Ok(())
    })
    .await;
}
