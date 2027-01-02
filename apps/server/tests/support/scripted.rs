//! The scripted network: one bitcoin regtest network whose wallets,
//! broadcasts, balances and chain answer as its [`Script`] says, composed
//! from `base::testing` doubles.

use std::{
    cell::RefCell,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use base::{
    Asset, AssetInfo, Assets, Chain, Indexer, Line, Network, NetworkConfig, Networked, Service,
    Tracking, TransactionError, TransactionIndexer, WalletFactoryBroadcaster, WalletIndexer,
    testing::{Broadcasts, Keys, Served, Unasked, fixtures},
};
use error::Context as _;

use crate::{
    models::organization::OrgId,
    usecase::{
        Containers, OrgTransport, Transport,
        containers::{Container, OrgContainer},
    },
};

/// The scripted network.
pub(crate) fn network() -> Network {
    Network::new(Chain::new("bitcoin"), "regtest")
}

/// How the scripted network answers: its wallets sign as `keys` say, its
/// broadcasts answer as `broadcasts` says; the chain's balance reads, when
/// it has them; the chain its indexer reads (none: an empty one, or
/// [`days`] with a depth limit; `hung`: one that never answers); how its
/// payments are checked and bumped; `relay`: each broadcast also sent to the
/// network's nodes (`sendrawtransaction`), their answer ignored.
pub(crate) struct Script {
    pub(crate) keys: Keys,
    pub(crate) broadcasts: Arc<Broadcasts>,
    pub(crate) balances: Option<Arc<dyn base::Balances>>,
    pub(crate) chain: Option<Served>,
    pub(crate) hung: bool,
    pub(crate) tracking: Tracking,
    pub(crate) relay: bool,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            keys: Keys::new(network()),
            broadcasts: Arc::default(),
            balances: None,
            chain: None,
            hung: false,
            tracking: Tracking::default(),
            relay: false,
        }
    }
}

/// A chain whose tip is block 100, block `p` made `100 - p` days ago.
fn days() -> Served {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs();
    let block = |position: u64| {
        let mut block = fixtures::block(&network(), position, 0, vec![]);
        block.header.timestamp = Some(now - (100 - position) * 86_400);
        block
    };
    Served::new((0..=100).map(block).collect(), 0)
}

/// Broadcasts, each also sent to `client`'s nodes first.
struct Relayed {
    client: Arc<dyn rpc::Client>,
    broadcasts: Arc<Broadcasts>,
}

#[async_trait::async_trait]
impl base::Broadcaster for Relayed {
    async fn broadcast(&self, transaction: &base::Transaction) -> Result<(), TransactionError> {
        let raw = hex::encode(&transaction.bytes);
        let request = rpc::Request::once("sendrawtransaction", serde_json::json!([raw]));
        let _answer = rpc::Client::broadcast(&*self.client, request).await;
        base::Broadcaster::broadcast(&*self.broadcasts, transaction).await
    }
}

/// A chain whose node never answers.
struct Hung;

impl Networked for Hung {
    fn network(&self) -> &Network {
        Unpriced.network()
    }
}

#[async_trait::async_trait]
impl base::Chained for Hung {
    async fn tips(&self) -> ::error::Result<base::Tips> {
        std::future::pending().await
    }

    fn confirmations(&self) -> u64 {
        0
    }

    async fn block(&self, _: u64) -> ::error::Result<Option<base::Block>> {
        std::future::pending().await
    }
}

/// The fee rates of a network that prices no sends.
struct Unpriced;

impl Networked for Unpriced {
    fn network(&self) -> &Network {
        static NETWORK: std::sync::OnceLock<Network> = std::sync::OnceLock::new();
        NETWORK.get_or_init(network)
    }
}

#[async_trait::async_trait]
impl base::FeeRateProvider for Unpriced {
    async fn rate(&self) -> Result<base::FeeRate, TransactionError> {
        unimplemented!("these tests price no sends")
    }
}

thread_local! {
    /// The script the next scripted network is built with; [`Scripted::new`]
    /// takes it, on the thread that registers the network.
    static SCRIPT: RefCell<Option<Arc<Script>>> = const { RefCell::new(None) };
}

/// The scripted network's chain, as its [`Script`] (taken from [`SCRIPT`])
/// says. Its line is the final block with balances, else its depth limit.
struct Scripted {
    script: Arc<Script>,
    max_depth: Option<u64>,
}

impl base::ServiceFactory for Scripted {
    const CHAIN: Chain = Chain::from_static("bitcoin");

    fn new(config: &NetworkConfig) -> ::error::Result<Self> {
        Ok(Self {
            script: SCRIPT.take().context("no script is set")?,
            max_depth: config.max_depth,
        })
    }

    fn service(
        &self,
        storage: &base::Storage,
        client: Arc<dyn rpc::Client>,
    ) -> ::error::Result<Service> {
        let chain = match (&self.script.chain, self.max_depth) {
            (Some(chain), _) => chain.clone(),
            (None, Some(_)) => days(),
            (None, None) => Served::empty(network()),
        };
        let balances = self.script.balances.clone();
        let line = match &balances {
            Some(_) => Line::Final,
            None => Line::Depth(self.max_depth.unwrap_or(u64::MAX)),
        };
        let chain: Arc<dyn base::Chained> = if self.script.hung {
            Arc::new(Hung)
        } else {
            Arc::new(chain.with_line(line))
        };
        let wallets = WalletIndexer::new(storage.indexes.clone(), chain.clone(), balances);
        let transactions =
            TransactionIndexer::new(storage.transaction_indexes.clone(), chain.clone(), None);
        let indexer = Indexer::new(
            chain,
            storage.blocks.clone(),
            vec![Arc::new(wallets), Arc::new(transactions)],
            Duration::from_secs(3_600),
        );
        Ok(Service {
            indexer: Arc::new(indexer),
            wallets: WalletFactoryBroadcaster {
                network: network(),
                factory: Arc::new(Priced(self.script.keys.clone())),
                broadcaster: if self.script.relay {
                    Arc::new(Relayed {
                        client: client.clone(),
                        broadcasts: self.script.broadcasts.clone(),
                    })
                } else {
                    self.script.broadcasts.clone()
                },
            },
            assets: Assets::from_iter([AssetInfo {
                asset: Asset::native(network()),
                decimals: 8,
                name: Some("Bitcoin".to_owned()),
                ticker: Some("BTC".to_owned()),
                display_decimals: None,
            }]),
            storage: storage.clone(),
            client,
            dated: None,
            balances: self.script.balances.clone(),
            confirmer: None,
            confirmations: 0,
            tracking: self.script.tracking,
            rates: Arc::new(Unpriced),
        })
    }
}

/// The script's keys, every send priced one atomic unit (a round reads
/// the estimator).
struct Priced(Keys);

#[async_trait::async_trait]
impl base::WalletFactory for Priced {
    async fn generate(&self) -> ::error::Result<crypto::SecretBytes> {
        self.0.generate().await
    }

    async fn from_pk(&self, secret: crypto::SecretBytes) -> ::error::Result<Arc<dyn base::Wallet>> {
        self.0.from_pk(secret).await
    }

    async fn from_pk_text(&self, text: &str) -> ::error::Result<Arc<dyn base::Wallet>> {
        self.0.from_pk_text(text).await
    }

    fn parse_address(&self, text: &str) -> ::error::Result<base::Address> {
        self.0.parse_address(text)
    }

    fn transaction(&self, asset: &Asset) -> Result<Box<dyn base::Builder>, TransactionError> {
        self.0.transaction(asset)
    }

    fn carries(&self, asset: &Asset, units: &base::Decimal) -> bool {
        self.0.carries(asset, units)
    }

    fn fees(&self) -> Arc<dyn base::FeeEstimator> {
        Arc::new(base::testing::Fees::new(
            network(),
            "1".parse().expect("a decimal"),
        ))
    }
}

/// The scripted network as registered; its nodes are read [`Unasked`].
fn config(max_depth: Option<u64>) -> NetworkConfig {
    NetworkConfig {
        network: network(),
        chain_id: Some(Unasked::CHAIN_ID.to_owned()),
        testnet: true,
        block_time: Duration::from_secs(600),
        confirmations: 0,
        max_depth,
        explorer_address: None,
        explorer_transaction: None,
        settings: serde_json::json!({}),
        assets: Vec::new(),
    }
}

type ScriptEntry = (Weak<Container>, Arc<Script>, Option<u64>);

/// Remembers the script and depth limit behind each live global test
/// container so [`running`] can build matching per-organization containers
/// without repeating arguments at every call site.
fn scripts() -> &'static Mutex<Vec<ScriptEntry>> {
    static SCRIPTS: OnceLock<Mutex<Vec<ScriptEntry>>> = OnceLock::new();
    SCRIPTS.get_or_init(Mutex::default)
}

fn remember(container: &Arc<Container>, script: Arc<Script>, max_depth: Option<u64>) {
    let mut table = scripts().lock().unwrap_or_else(|e| e.into_inner());
    table.retain(|(weak, ..)| weak.strong_count() > 0);
    table.push((Arc::downgrade(container), script, max_depth));
}

fn recall(container: &Arc<Container>) -> (Arc<Script>, Option<u64>) {
    let target = Arc::downgrade(container);
    let table = scripts().lock().unwrap_or_else(|e| e.into_inner());
    table
        .iter()
        .find(|(weak, ..)| Weak::ptr_eq(weak, &target))
        .map(|(_, script, depth)| (script.clone(), *depth))
        .unwrap_or_else(|| (Arc::default(), None))
}

/// The global container of the scripted network over `db`.
pub(crate) fn container(db: &crate::db::Db, script: Arc<Script>) -> Arc<Container> {
    limited(db, &OrgId::default_org(), script, None)
}

/// `container` as the shared global container, with organization `default`'s
/// container sharing its live fallback transport when the scripted network is
/// registered on `container`.
pub(crate) fn running(db: &crate::db::Db, container: &Arc<Container>) -> Arc<Containers> {
    let queue = crate::usecase::tasks::queue(db.clone());
    let containers = Containers::new(db.clone(), queue, Default::default(), Default::default())
        .with_server(container.clone());
    let containers = match container.transport(&network()) {
        Ok(fallback) => {
            let (script, max_depth) = recall(container);
            let default = org_container(
                db,
                &OrgId::default_org(),
                script,
                max_depth,
                (*fallback).clone(),
            );
            containers.with(OrgId::default_org(), default)
        }
        Err(_) => containers,
    };
    Arc::new(containers)
}

/// One shared global container and one per-organization container for each
/// organization in `orgs`, all falling back to the shared global transport.
pub(crate) fn running_each(
    db: &crate::db::Db,
    script: &Arc<Script>,
    orgs: &[&str],
) -> Arc<Containers> {
    let global = container(db, script.clone());
    let fallback = (*global.transport(&network()).expect("scripted network")).clone();
    let queue = crate::usecase::tasks::queue(db.clone());
    let base = Containers::new(db.clone(), queue, Default::default(), Default::default())
        .with_server(global);
    let every = orgs.iter().fold(base, |containers, org| {
        let org = OrgId::parse(org).expect("an id");
        let built = org_container(db, &org, script.clone(), None, fallback.clone());
        containers.with(org, built)
    });
    Arc::new(every)
}

/// Server [`container`], with a depth limit of `max_depth` positions.
pub(crate) fn limited(
    db: &crate::db::Db,
    _org: &OrgId,
    script: Arc<Script>,
    max_depth: Option<u64>,
) -> Arc<Container> {
    let container = Container::new(crate::usecase::sdk::ServerStores::storage(
        db.clone(),
        Default::default(),
    ));
    let config = config(max_depth);
    let node: Arc<dyn rpc::Client> = Arc::new(rpc::testing::Script::default());

    let transport = Transport::from_clients::<Unasked>(&config, vec![node], Some(db.clone()));
    SCRIPT.set(Some(script.clone()));
    container.register::<Scripted>(config, transport);
    let container = Arc::new(container);
    remember(&container, script, max_depth);
    container
}

/// Per-organization container of `org` with depth limit `max_depth` and a
/// default fallback platform transport (for tests calling `wallets::create_index`
/// directly).
pub(crate) fn limited_org(
    db: &crate::db::Db,
    org: &OrgId,
    script: Arc<Script>,
    max_depth: Option<u64>,
) -> Arc<OrgContainer> {
    let global = limited(db, org, script.clone(), max_depth);
    let fallback = (*global.transport(&network()).expect("scripted network")).clone();
    org_container(db, org, script, max_depth, fallback)
}

/// Per-organization container for `org` backed by [`OrgTransport`] whose
/// fallback is the global container's platform `Transport`.
pub(crate) fn org_container(
    db: &crate::db::Db,
    org: &OrgId,
    script: Arc<Script>,
    max_depth: Option<u64>,
    fallback: Transport,
) -> Arc<OrgContainer> {
    let container = OrgContainer::new(crate::usecase::sdk::Stores::storage(
        db.clone(),
        org.clone(),
    ));
    let config = config(max_depth);
    let custom =
        Transport::new::<Unasked>(&config, db.clone(), crate::usecase::http, rpc::Policy::Any);
    let transport = OrgTransport::new(custom, fallback);
    SCRIPT.set(Some(script));
    container.register::<Scripted>(config, transport);
    Arc::new(container)
}
