//! The initial shared application models. PG requires
//! `HASHINBOX_TEST_DATABASE_URL` to an empty, disposable database.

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

fn database_url() -> (String, Option<tempfile::TempDir>) {
    #[cfg(feature = "sqlite")]
    {
        let directory = tempfile::tempdir().expect("temporary database");
        let url = directory.path().join("test.db").display().to_string();
        (url, Some(directory))
    }
    #[cfg(feature = "pg")]
    {
        (
            std::env::var("HASHINBOX_TEST_DATABASE_URL")
                .expect("set HASHINBOX_TEST_DATABASE_URL to an empty disposable PG database"),
            None,
        )
    }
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
    let (url, _directory) = database_url();
    let storage = Storage {
        db: url.as_str().into(),
    };
    let empty = Db::open_pool(&storage).expect("empty application database");
    let mut conn = empty.conn().await.expect("empty database connection");
    conn.batch_execute("CREATE VIEW hashinbox_initialization_sentinel AS SELECT 'kept' AS marker;")
        .await
        .expect("create pre-existing view");
    drop(conn);

    let cli =
        Cli::try_parse_from(["hashinbox", "migration", "--db", &url]).expect("migration arguments");
    let rejected = crate::run(cli).await;
    let mut conn = empty.conn().await.expect("sentinel connection");
    let marker = diesel::sql_query("SELECT marker AS value FROM hashinbox_initialization_sentinel")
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

    let cli =
        Cli::try_parse_from(["hashinbox", "migration", "--db", &url]).expect("migration arguments");
    crate::run(cli)
        .await
        .expect("initialize the empty database");
    let db = Db::open(&storage).await.expect("application database");

    let outcome = AssertUnwindSafe(async {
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

        let repeated = Cli::try_parse_from(["hashinbox", "migration", "--db", &url])?;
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
        Ok::<_, AnyError>(())
    })
    .catch_unwind()
    .await;

    drop(db);
    #[cfg(feature = "pg")]
    {
        let cleanup = Db::open(&storage).await.expect("cleanup connection");
        cleanup
            .conn()
            .await
            .expect("cleanup connection")
            .batch_execute("DROP TABLE setting; DROP TABLE market;")
            .await
            .expect("drop the two tables initialized by this test");
    }
    match outcome {
        Ok(result) => result.expect("application model operations"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[tokio::test]
async fn ids_and_json_keep_their_text_representation() -> Result<(), AnyError> {
    let (url, _directory) = database_url();
    let storage = Storage {
        db: url.as_str().into(),
    };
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
}

#[cfg(feature = "pg")]
#[tokio::test]
async fn pg_serve_is_rejected_before_opening_a_database() {
    let cli = Cli::try_parse_from(["hashinbox", "serve", "--db", "invalid connection"])
        .expect("serve arguments");
    let error = crate::run(cli).await.expect_err("serve is not ported yet");
    assert!(error.to_string().contains("not serve"));
}
