//! Temp databases: a migrated one alone ([`fresh`]) or with the scripted
//! network's rows ([`seeded`]). Each is a schema named after a temporary
//! directory, in the disposable database
//! `HASHINBOX_TEST_DATABASE_URL` names: its user may create schemas (they are
//! left behind), and it lends each running test a pool's connections (16
//! tests at once want `max_connections` above the default 100).

use base::{
    Address, BlockHeader, BlockStore, Blocks, Confirmed, Holding, Holdings, IndexState, InputStore,
    Inputs, IntoIndex, Kept, Network, Spends, TransactionIndex, TransactionIndexStore, WalletIndex,
    WalletIndexStore,
};
use dsql::prelude::SimpleAsyncConnection as _;

use crate::{
    db::Db,
    models::{
        market_candle_1h::MarketCandles1hExchangeAssetMapCached, organization::OrgId,
        transaction::TransactionId, transaction_index,
    },
    usecase::sdk::{ServerStores, Stores},
};

/// Test-only composite store wiring the real production RX indexer
/// ([`ServerStores`]) alongside one organization's TX store ([`Stores`]).
#[derive(Clone)]
pub(crate) struct TestStores {
    server: ServerStores,
    org: Stores,
}

impl TestStores {
    /// Server RX stores + `org`'s TX stores on `db`, valuing legs by `candles`.
    pub(crate) fn new(db: Db, org: OrgId, candles: MarketCandles1hExchangeAssetMapCached) -> Self {
        Self {
            server: ServerStores::new(db.clone(), candles),
            org: Stores::new(db, org),
        }
    }

    pub(crate) const fn db(&self) -> &Db {
        self.org.db()
    }

    pub(crate) const fn org(&self) -> &OrgId {
        self.org.org()
    }
}

#[async_trait::async_trait]
impl BlockStore for TestStores {
    async fn insert(&self, blocks: &Blocks) -> error::Result<Kept> {
        BlockStore::insert(&self.server, blocks).await
    }

    async fn find_last(&self, network: &Network) -> error::Result<Option<BlockHeader>> {
        BlockStore::find_last(&self.server, network).await
    }

    async fn delete(&self, network: &Network, from: u64) -> error::Result<()> {
        BlockStore::delete(&self.server, network, from).await
    }
}

#[async_trait::async_trait]
impl WalletIndexStore for TestStores {
    async fn insert(&self, index: &dyn IntoIndex<WalletIndex>) -> error::Result<()> {
        WalletIndexStore::insert(&self.org, index).await
    }

    async fn find_next(
        &self,
        network: &Network,
        from: u64,
        through: Option<u64>,
    ) -> error::Result<Option<u64>> {
        WalletIndexStore::find_next(&self.server, network, from, through).await
    }

    async fn find_all(&self, network: &Network) -> error::Result<Vec<WalletIndex>> {
        WalletIndexStore::find_all(&self.server, network).await
    }

    async fn find_behind(
        &self,
        network: &Network,
        below: u64,
        limit: usize,
    ) -> error::Result<Vec<WalletIndex>> {
        WalletIndexStore::find_behind(&self.server, network, below, limit).await
    }

    async fn move_start(&self, index: &WalletIndex, start: u64) -> error::Result<()> {
        WalletIndexStore::move_start(&self.server, index, start).await
    }

    async fn set_state(
        &self,
        index: &WalletIndex,
        state: IndexState,
        reason: Option<&str>,
    ) -> error::Result<()> {
        WalletIndexStore::set_state(&self.server, index, state, reason).await
    }

    async fn settle(
        &self,
        index: &WalletIndex,
        below: u64,
        holding: &Holding,
    ) -> error::Result<bool> {
        WalletIndexStore::settle(&self.server, index, below, holding).await
    }

    async fn restart(&self, index: &WalletIndex, birthday: u64) -> error::Result<()> {
        WalletIndexStore::restart(&self.server, index, birthday).await
    }
}

#[async_trait::async_trait]
impl TransactionIndexStore for TestStores {
    async fn insert(&self, index: &dyn IntoIndex<TransactionIndex>) -> error::Result<()> {
        let index = index.index().await?;
        dsql::with_conn(self.org.db(), async |c| {
            transaction_index::db::insert(c, self.org.org(), &index).await
        })
        .await
    }

    async fn find_all(&self, network: &Network) -> error::Result<Vec<TransactionIndex>> {
        TransactionIndexStore::find_all(&self.server, network).await
    }

    async fn move_start(&self, index: &TransactionIndex, start: u64) -> error::Result<()> {
        TransactionIndexStore::move_start(&self.server, index, start).await
    }

    async fn set_state(
        &self,
        index: &TransactionIndex,
        state: IndexState,
        reason: Option<&str>,
    ) -> error::Result<()> {
        TransactionIndexStore::set_state(&self.server, index, state, reason).await
    }

    async fn settle(&self, index: &TransactionIndex, confirmed: &Confirmed) -> error::Result<()> {
        TransactionIndexStore::settle(&self.server, index, confirmed).await
    }

    async fn give_up(&self, index: &TransactionIndex) -> error::Result<()> {
        TransactionIndexStore::give_up(&self.server, index).await
    }

    async fn delete(&self, index: &TransactionIndex) -> error::Result<()> {
        let id = TransactionId::new(&index.transaction.network, &index.transaction.id)?;
        dsql::with_conn(self.org.db(), async |c| {
            transaction_index::db::delete(c, self.org.org(), &id).await
        })
        .await?;
        Ok(())
    }

    async fn find_sent(&self, sender: &Address) -> error::Result<Vec<base::Transaction>> {
        TransactionIndexStore::find_sent(&self.org, sender).await
    }
}

#[async_trait::async_trait]
impl InputStore for TestStores {
    async fn find_unspent(&self, addresses: &[Address]) -> error::Result<Inputs> {
        InputStore::find_unspent(&self.org, addresses).await
    }
}

#[async_trait::async_trait]
impl Holdings for TestStores {
    async fn holds(&self, spends: &Spends) -> error::Result<Vec<bool>> {
        Holdings::holds(&self.org, spends).await
    }
}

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
const OWNED: [&str; 5] = [
    "\"transaction\"",
    "leg",
    "wallet",
    "wallet_index",
    "transaction_index",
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

/// The global scripted network and its native asset.
pub(crate) fn scripted() -> &'static str {
    "INSERT INTO network (chain, network, testnet, enabled, block_time_ms, confirmations)
     VALUES ('bitcoin', 'regtest', TRUE, TRUE, 600000, 0)
     ON CONFLICT (chain, network) DO NOTHING;
     INSERT INTO network_asset (chain, network, asset, kind, ticker, decimals)
     VALUES ('bitcoin', 'regtest', 'native', 'native', 'BTC', 8)
     ON CONFLICT (chain, network, asset) DO NOTHING;"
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
pub(crate) async fn seeded() -> (TestStores, Db, tempfile::TempDir) {
    let (db, directory) = fresh().await;
    let mut conn = db.conn().await.expect("a connection");
    dsql::begin(&mut conn, async |tx| tx.batch_execute(scripted()).await)
        .await
        .expect("the scripted network is seeded");
    drop(conn);
    let stores = TestStores::new(db.clone(), OrgId::default_org(), Default::default());
    (stores, db, directory)
}
