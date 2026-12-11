//! Wallet ownership writes, public reads, tags and selectors on both stores.

use base::{Address, Asset, Chain, Network};
use dsql::{Page, prelude::SimpleAsyncConnection as _};
use trigger::selection::Selector;

use super::db;
use crate::{
    backend_tests::with_db,
    models::{network, wallet_index::db as indexes},
    usecase::{Transport, sdk::Stores, wallets},
};

const ALICE: &str = "bitcoin.regtest.alice";
const BOB: &str = "bitcoin.regtest.bob";

#[tokio::test]
async fn competing_wallet_creates_refuse_the_losing_key_import() {
    with_db(async |database| competing_claim(database, false).await).await;
}

#[tokio::test]
async fn competing_claims_on_a_watch_only_wallet_refuse_the_losing_key_import() {
    with_db(async |database| competing_claim(database, true).await).await;
}

async fn competing_claim(database: &crate::db::Db, already_watched: bool) {
    // Public Ethereum fixture: private scalar 1 derives this address.
    const ADDRESS: &str = "0x7e5f4552091a69125d5dfcb7b8c2659029395bdf";
    let mut a = database.conn().await.unwrap();
    let mut b = database.conn().await.unwrap();
    let network = Network::new(Chain::new("ethereum"), "sepolia");
    let config = (&network::db::get(&mut a, &network).await.unwrap()).into();
    let container = base::Container::new(Stores::storage(database.clone(), Default::default()));
    let transport = Transport::from_clients::<chain_ethereum::Info>(&config, vec![], None);
    container.register::<chain_ethereum::Factory>(config, transport);
    let claim = |external_id: Option<&str>, import: bool| wallets::NewWallet {
        network: network.clone(),
        address: Some(ADDRESS.to_owned()),
        external_id: external_id.map(str::to_owned),
        secret: import.then(|| format!("{:064x}", 1)),
    };
    if already_watched {
        let (created, kept) = wallets::create(&container, &mut a, claim(None, false))
            .await
            .unwrap();
        assert!(created && !kept.keyed && kept.external_id.is_none());
    }

    #[cfg(feature = "pg")]
    let waiter = crate::backend_tests::pg_pid(&mut b).await;
    let losing = wallets::create(&container, &mut b, claim(Some("loser"), true));
    tokio::pin!(losing);
    let ((created, winner), error) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            let winner = dsql::begin(&mut a, async |tx| {
                let winner = wallets::create(&container, tx, claim(Some("winner"), false)).await?;
                // Start the competing create while the winner is uncommitted.
                // PG must observe it blocked on this very writer before commit;
                // SQLite serializes at BEGIN IMMEDIATE, before any wallet reads.
                tokio::select! {
                    biased;
                    _ = &mut losing => panic!("competing create finished before winner committed"),
                    () = async {
                        #[cfg(feature = "pg")]
                        crate::backend_tests::wait_for_waiter(tx, waiter).await;
                    } => {}
                }
                Ok::<_, error::Error>(winner)
            })
            .await
            .unwrap();
            let conflict = losing.await.err().expect("conflicting external_id");
            (winner, conflict)
        })
        .await
        .expect("wallet claims must not deadlock");
    assert_eq!(created, !already_watched);
    assert_eq!(winner.external_id.as_deref(), Some("winner"));
    assert_eq!(error.kind, error::Kind::AlreadyExists);
    let kept = db::get(&mut a, &winner.id).await.unwrap();
    assert_eq!(kept.external_id, winner.external_id);
    assert!(!kept.keyed, "the rejected key import must roll back");
    assert!(db::get_signer(&mut a, &winner.id).await.unwrap().is_none());
}

#[tokio::test]
async fn wallet_pages_tags_and_nested_selectors_preserve_parent_and_amount_boundaries() {
    with_db(check_wallets).await;
}

async fn check_wallets(database: &crate::db::Db) {
    let mut a = database.conn().await.unwrap();
    let mut b = database.conn().await.unwrap();
    let secret = dsql::choose!([sqlite] => "X'01'", [pg] => "decode('01','hex')");
    a.batch_execute(&format!("
            INSERT INTO wallet (id,chain,network,address,curve,secret) VALUES
                ('{ALICE}','bitcoin','regtest','alice','secp256k1',{secret}),
                ('{BOB}','bitcoin','regtest','bob',NULL,NULL);
            INSERT INTO wallet_index (id,wallet_id,asset,requested_from,birthday,indexed_at,state) VALUES
                ('{ALICE}.native','{ALICE}','native',0,0,2,0),
                ('{ALICE}.zero','{ALICE}','zero',0,0,2,0),
                ('{ALICE}.neg','{ALICE}','neg',0,0,2,0),
                ('{ALICE}.unknown','{ALICE}','unknown',0,0,NULL,0);
            INSERT INTO leg (id,leg_index,kind,address,asset,amount,wallet_index_id,position,seq,total,total_received,total_sent) VALUES
                ('pos',0,6,'alice','native','0.0000000000000000000001','{ALICE}.native',2,0,'0.0000000000000000000001','0','0'),
                ('neg',0,6,'alice','neg','-0.1','{ALICE}.neg',2,0,'-0.1','0','0');
        ")).await.unwrap();
    let (red, blue) = tokio::join!(
        db::update_tag(&mut a, ALICE, "red", true),
        db::update_tag(&mut b, ALICE, "blue", true)
    );
    assert_eq!((red.unwrap(), blue.unwrap()), (Some(true), Some(true)));
    assert_eq!(
        db::update_tag(&mut a, ALICE, "red", true).await.unwrap(),
        Some(false)
    );
    assert_eq!(db::count_tags(&mut a).await.unwrap(), 2);
    let first = || Page {
        after: None,
        limit: 1,
    };
    assert_eq!(db::find_tags_page(&mut a, first()).await.unwrap(), ["blue"]);
    let mut wallets = db::find_page(&mut a, first()).await.unwrap();
    assert_eq!(wallets.len(), 1);
    let alice = wallets.pop().unwrap();
    assert_eq!(alice.id.as_ref(), ALICE);
    assert!(alice.keyed && alice.secret.0.is_none());
    assert_eq!(
        alice.tags.0.iter().map(String::as_str).collect::<Vec<_>>(),
        ["blue", "red"]
    );
    assert_eq!(alice.indexes.len(), 4);
    assert_eq!(alice.indexes["unknown"].balance_pending, None);
    assert_eq!(
        alice.indexes["native"].balance_pending.as_deref(),
        Some("0.0000000000000000000001")
    );
    let wallet = db::find_page(
        &mut a,
        Page {
            after: Some(ALICE.into()),
            limit: 1,
        },
    )
    .await
    .unwrap()
    .pop()
    .unwrap();
    assert_eq!(wallet.id.as_ref(), BOB);
    assert!(wallet.indexes.is_empty());
    assert!(db::get(&mut a, BOB).await.unwrap().indexes.is_empty());
    let network = Network::new(Chain::new("bitcoin"), "regtest");
    let address = Address::new(network.clone(), "alice");
    let held = indexes::find_held(
        &mut a,
        alice.indexes.values().map(|index| (&address, &index.asset)),
    )
    .await
    .unwrap();
    assert_eq!(held, [(address, Asset::native(network.clone()))]);
    let pick = Selector::All(vec![
        Selector::Tag("red".into()),
        Selector::Not(Box::new(Selector::Untagged {})),
        Selector::Any(vec![
            Selector::Ids(vec![]),
            Selector::Asset("native".into()),
        ]),
    ]);
    let selected = indexes::find_selected(&mut a, &network, &pick, 2)
        .await
        .unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id, format!("{ALICE}.native"));
    assert_eq!(
        db::update_tag(&mut a, ALICE, "red", false).await.unwrap(),
        Some(true)
    );
    assert!(
        indexes::find_selected(&mut a, &network, &pick, 2)
            .await
            .unwrap()
            .is_empty()
    );
}
