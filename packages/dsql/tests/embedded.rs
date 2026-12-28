//! The embedded Postgres, for real: it is downloaded, so the test is run by
//! name: `cargo test -p dsql --test embedded -- --ignored`.

use diesel::sql_types::Text;
use dsql::{Pool, Url, prelude::*};

#[derive(QueryableByName)]
struct Setting {
    #[diesel(sql_type = Text)]
    value: String,
}

async fn setting(pool: &Pool, name: &str) -> String {
    let mut conn = pool.conn().await.expect("a connection");
    let setting: Setting = diesel::sql_query("SELECT current_setting($1) AS value")
        .bind::<Text, _>(name)
        .get_result(&mut conn)
        .await
        .expect("the setting");
    setting.value
}

#[tokio::test]
#[ignore = "downloads Postgres"]
async fn a_folders_postgres_keeps_its_data_and_is_run_by_one_process() {
    let folder = tempfile::tempdir().expect("a folder");
    // Names and a password only quoting keeps whole.
    let url = format!(
        "postgres://o%27wn%22er:p%27w%22d@localhost/my%20db?embedded={}/pg",
        folder.path().display()
    );
    let url = Url::parse(&url).expect("a URL");
    let pool = Pool::from_url(url.clone()).await.expect("started");
    // What the crate turns off.
    assert_eq!(setting(&pool, "fsync").await, "on");
    assert_eq!(setting(&pool, "listen_addresses").await, "localhost");
    assert_eq!(setting(&pool, "is_superuser").await, "off");
    assert_ne!(setting(&pool, "port").await, "5432");
    let mut conn = pool.conn().await.expect("a connection");
    conn.batch_execute("CREATE TABLE kept (id BIGINT); INSERT INTO kept VALUES (1)")
        .await
        .expect("a table");
    drop(conn);

    let second = Pool::from_url(url.clone()).await.err().expect("in use");
    assert_eq!(second.kind, error::Kind::FailedPrecondition);

    let pid = folder.path().join("pg/data/postmaster.pid");
    assert!(pid.exists());
    pool.close().await.expect("stopped");
    assert!(!pid.exists());
    drop(pool);

    let pool = Pool::from_url(url).await.expect("started again");
    let mut conn = pool.conn().await.expect("a connection");
    let changed = diesel::sql_query("DELETE FROM kept")
        .execute(&mut conn)
        .await;
    assert_eq!(changed.expect("the table"), 1);

    // Without `close`, the last clone stops it.
    drop(conn);
    drop(pool);
    assert!(!pid.exists());
}
