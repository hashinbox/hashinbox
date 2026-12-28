//! Temp databases: a migrated one alone ([`fresh`]) or with the scripted
//! network's rows ([`seeded`]). Each is a schema named after a temporary
//! directory, in the disposable database
//! `HASHINBOX_TEST_DATABASE_URL` names: its user may create schemas (they are
//! left behind), and it lends each running test a pool's connections (16
//! tests at once want `max_connections` above the default 100).

use dsql::prelude::SimpleAsyncConnection as _;

use crate::{db::Db, models::organization::OrgId, usecase::sdk::Stores};

/// `sql` with its blob literals (`x'0a'`) as Postgres writes them:
/// `'\x0a'`.
pub(crate) fn blobs(sql: &str) -> String {
    let mut written = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(at) = rest.find("x'") {
        let (before, literal) = rest.split_at(at);
        let hex = &literal[2..];
        let end = hex.find('\'').filter(|&end| {
            hex[..end].bytes().all(|digit| digit.is_ascii_hexdigit())
                && !before.ends_with(|last: char| last.is_ascii_alphanumeric())
        });
        written.push_str(before);
        match end {
            Some(end) => {
                written.push_str("'\\x");
                written.push_str(&hex[..=end]);
                rest = &hex[end + 1..];
            }
            None => {
                written.push_str("x'");
                rest = hex;
            }
        }
    }
    written + rest
}

/// The test database's URL.
fn database() -> String {
    std::env::var("HASHINBOX_TEST_DATABASE_URL")
        .expect("HASHINBOX_TEST_DATABASE_URL names a disposable Postgres database")
}

/// The schema of `directory`'s database: the directory's name.
fn schema(directory: &tempfile::TempDir) -> &str {
    let name = directory.path().file_name().expect("a directory name");
    name.to_str().expect("an ASCII directory name")
}

/// A new directory, and the empty schema named after it.
async fn directory() -> tempfile::TempDir {
    let directory = tempfile::Builder::new()
        .prefix("hashinbox_")
        .tempdir()
        .expect("a temporary directory");
    let pool = dsql::Pool::from_url(dsql::Url::parse(&database()).expect("a URL"))
        .await
        .expect("the test database");
    let mut conn = pool.conn().await.expect("a connection");
    conn.batch_execute(&format!("CREATE SCHEMA \"{}\"", schema(&directory)))
        .await
        .expect("the schema is created");
    directory
}

/// The URL of `directory`'s database: the test database, through its
/// schema.
pub(crate) fn url(directory: &tempfile::TempDir) -> dsql::Url {
    let url = database();
    let start = if url.contains('?') { '&' } else { '?' };
    let schema = schema(directory);
    let url = format!("{url}{start}options=-c%20search_path%3D%22{schema}%22");
    dsql::Url::parse(&url).expect("a URL")
}

/// The tables [`rows`] fills in the organization of.
const OWNED: [&str; 10] = [
    "block",
    "\"transaction\"",
    "leg",
    "wallet",
    "wallet_index",
    "transaction_index",
    "network",
    "network_asset",
    "network_index",
    "network_endpoint",
];

/// `sql` (as [`blobs`] writes it) with every row it inserts into a table of
/// [`OWNED`] without an organization being `org`'s: the column has a default
/// while it runs, and none after, so the server's own writes must name one.
pub(crate) fn rows(org: &str, sql: &str) -> String {
    let each = |change: &str| {
        OWNED
            .map(|table| format!("ALTER TABLE {table} ALTER org_id {change};"))
            .concat()
    };
    let (set, unset) = (each(&format!("SET DEFAULT '{org}'")), each("DROP DEFAULT"));
    format!("{set}{};{unset}", blobs(sql))
}

/// The scripted network and its native asset, as rows of `org`.
pub(crate) fn scripted(org: &str) -> String {
    let network = "
        INSERT INTO network (chain, network, testnet, enabled, block_time_ms, confirmations)
        VALUES ('bitcoin', 'regtest', TRUE, TRUE, 600000, 0);
        INSERT INTO network_asset (chain, network, asset, kind, ticker, decimals)
        VALUES ('bitcoin', 'regtest', 'native', 'native', 'BTC', 8)";
    rows(org, network)
}

/// A new database with the schema applied, and its directory.
pub(crate) async fn fresh() -> (Db, tempfile::TempDir) {
    let directory = directory().await;
    let db = Db::migrate(url(&directory))
        .await
        .expect("the database is created");
    (db, directory)
}

/// [`fresh`], with the scripted network: its `network` and native
/// `network_asset` rows (no `network_index` row: no tip known yet); and
/// the stores on it.
pub(crate) async fn seeded() -> (Stores, Db, tempfile::TempDir) {
    let (db, directory) = fresh().await;
    let mut conn = db.conn().await.expect("a connection");
    dsql::begin(&mut conn, async |tx| {
        tx.batch_execute(&scripted("default")).await
    })
    .await
    .expect("the scripted network is seeded");
    drop(conn);
    let stores = Stores::new(db.clone(), OrgId::default_org(), Default::default());
    (stores, db, directory)
}
