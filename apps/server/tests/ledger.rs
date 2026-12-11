//! Ledger contracts at the application write boundary, on the selected backend.

#[path = "ledger_overlap.rs"]
mod overlap;

use std::time::Duration;

use base::{
    Address, Asset, Chain, Decimal, Holding, Leg, Network, Progress, Transaction, TransactionIndex,
    TransactionState, WalletIndex, WalletIndexStore as _,
    testing::fixtures::{block, payment, run},
};
use dsql::{Conn, prelude::*};
use tokio::sync::oneshot;

pub(crate) use crate::backend_tests::with_db;
use crate::{
    db::Db,
    models::{
        NetworkIndex, leg, market::Quote, market_candle_1h::MarketCandles1hExchangeAssetMapCached,
        network_index, transaction, transaction_index, wallet_index,
    },
    usecase::{accounting, blocks, indexes::transaction as payments, sdk::Stores},
};

const ALICE: &str = "bitcoin.regtest.alice.native";

struct Ledger {
    network: Network,
    watch: WalletIndex,
    candles: MarketCandles1hExchangeAssetMapCached,
}

impl Ledger {
    async fn new(db: &Db) -> Self {
        let mut conn = db.conn().await.unwrap();
        conn.batch_execute(
            "INSERT INTO network (chain, network, testnet, enabled, block_time_ms, confirmations)
             VALUES ('bitcoin', 'regtest', TRUE, TRUE, 600000, 1);
             INSERT INTO network_asset (chain, network, asset, kind, ticker, decimals)
             VALUES ('bitcoin', 'regtest', 'native', 'native', 'BTC', 0);",
        )
        .await
        .unwrap();
        let network = Network::new(Chain::new("bitcoin"), "regtest");
        let watch = WalletIndex {
            address: Address::new(network.clone(), "alice"),
            asset: Asset::native(network.clone()),
            birthday: 0,
            requested_from: 0,
            progress: Progress::default(),
        };
        let candles = MarketCandles1hExchangeAssetMapCached::default();
        candles.add([&Quote {
            market: "binance",
            asset: "BTC".into(),
            usd: "1.234567891".parse().unwrap(),
            at: 0,
        }]);
        Stores::new(db.clone(), candles.clone())
            .insert(&watch)
            .await
            .unwrap();
        Self {
            network,
            watch,
            candles,
        }
    }

    async fn line(&self, conn: &mut Conn, confirmed: u64) {
        network_index::db::upsert(
            conn,
            &self.network,
            &NetworkIndex {
                tip: confirmed + 1,
                confirmed,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    async fn mine(&self, conn: &mut Conn, height: u64, transaction: Transaction) {
        let block = block(&self.network, height, 0, vec![transaction]);
        blocks::keep(conn, &run(&self.network, vec![block]), &self.candles)
            .await
            .unwrap();
    }

    async fn fund(&self, conn: &mut Conn, value: &str) {
        self.line(conn, 0).await;
        let unknown = wallet_index::db::get_at_tip(conn, ALICE).await.unwrap();
        assert_eq!(unknown.balance_confirmed, None);
        assert_eq!(unknown.balance_pending, None);
        assert_eq!(unknown.balance_confirmed_spendable, None);
        let mut funding = payment(&self.network, "fund", "alice", 1, None);
        let Leg::Received { amount, .. } = &mut funding.legs[0] else {
            unreachable!()
        };
        *amount = value.parse().unwrap();
        self.mine(conn, 0, funding).await;
    }

    fn send(&self, id: &str, fee: u64) -> Transaction {
        let mut tx = payment(&self.network, id, "elsewhere", 59, None);
        tx.legs.extend([
            Leg::Spent {
                address: self.watch.address.clone(),
                asset: self.watch.asset.clone(),
                amount: Decimal::from(59),
                coin: None,
            },
            Leg::Fee {
                address: self.watch.address.clone(),
                asset: self.watch.asset.clone(),
                amount: Decimal::from(fee),
            },
        ]);
        tx
    }

    fn pending(&self, id: &str, fee: u64) -> (transaction::Transaction, TransactionIndex) {
        Self::pending_tx(self.send(id, fee))
    }

    fn pending_tx(mut tx: Transaction) -> (transaction::Transaction, TransactionIndex) {
        tx.state = TransactionState::Pending;
        tx.order = None;
        let index = TransactionIndex {
            transaction: tx.id.clone(),
            broadcasted_at: 1,
            expires_height: None,
            found: None,
            reverted: false,
            progress: Progress::default(),
            confirmed: None,
        };
        (transaction::Transaction::try_from(&tx).unwrap(), index)
    }

    async fn record(&self, conn: &mut accounting::Write<'_>, id: &str) -> error::Result<()> {
        let (mut row, index) = self.pending(id, 1);
        payments::record(conn, &mut row, &index).await
    }
}

#[tokio::test]
async fn a_token_transfer_cannot_reserve_tokens_without_its_native_fee() {
    with_db(async |db| {
        let ledger = Ledger::new(db).await;
        let mut conn = db.conn().await.unwrap();
        let token = Asset {
            network: ledger.network.clone(),
            id: "token".into(),
        };
        conn.batch_execute(
            "INSERT INTO network_asset (chain, network, asset, kind, contract, ticker, decimals)
            VALUES ('bitcoin','regtest','token','contract','token','TEST',0)",
        )
        .await
        .unwrap();
        let watch = WalletIndex {
            asset: token.clone(),
            ..ledger.watch.clone()
        };
        Stores::new(db.clone(), ledger.candles.clone())
            .insert(&watch)
            .await
            .unwrap();
        ledger.fund(&mut conn, "1").await;
        let mut funding = payment(&ledger.network, "tokens", "alice", 100, None);
        let Leg::Received { asset, .. } = &mut funding.legs[0] else {
            unreachable!()
        };
        *asset = token.clone();
        ledger.mine(&mut conn, 1, funding).await;
        ledger.line(&mut conn, 1).await;

        for (fee, id, remaining) in [(2, "short", "100"), (1, "fits", "41")] {
            let mut transfer = ledger.send(id, fee);
            for leg in &mut transfer.legs {
                match leg {
                    Leg::Received { asset, .. } | Leg::Spent { asset, .. } => {
                        *asset = token.clone()
                    }
                    _ => (),
                }
            }
            let (mut row, index) = Ledger::pending_tx(transfer);
            let written = accounting::write(&mut conn, &ledger.network, async |tx| {
                payments::record(tx, &mut row, &index).await
            })
            .await;
            if fee == 2 {
                assert!(matches!(
                    written.unwrap_err().find::<transaction::Refused>(),
                    Some(transaction::Refused::Short)
                ));
                assert_eq!(transaction::db::count(&mut conn).await.unwrap(), (2, 0, 0));
                assert!(
                    transaction_index::db::find_all(&mut conn, &ledger.network)
                        .await
                        .unwrap()
                        .is_empty()
                );
                balances(&mut conn, "1", "1", "1", "0").await;
            } else {
                written.unwrap();
                balances(&mut conn, "1", "0", "0", "0").await;
            }
            let token_balance =
                wallet_index::db::get_at_tip(&mut conn, "bitcoin.regtest.alice.token")
                    .await
                    .unwrap();
            assert_eq!(
                token_balance.balance_confirmed_spendable.as_deref(),
                Some(remaining)
            );
        }
    })
    .await;
}

#[tokio::test]
async fn stale_broadcast_checkpoint_rolls_back_the_signed_payment_and_watch() {
    use crate::{
        models::{Task, task},
        usecase::workers::broadcast::checkpoint,
    };

    with_db(async |db| {
        let ledger = Ledger::new(db).await;
        let mut conn = db.conn().await.unwrap();
        ledger.fund(&mut conn, "100").await;
        let mut row = Task {
            topic: "bitcoin.regtest.alice".into(),
            kind: "broadcast".into(),
            status: task::status(tasks::Status::Running),
            run_at: 5000,
            deadline: None,
            attempts: 2,
            reason: None,
            input: "{}".into(),
            state: None,
        };
        let id = task::db::insert(&mut conn, &row, 0).await.unwrap();
        row.attempts = 1;
        row.state = Some(r#"{"txid":"stale"}"#.into());
        let stale = checkpoint(&mut conn, &ledger.network, &row, id, 1, 1, async |tx| {
            ledger.record(tx, "stale").await
        })
        .await
        .unwrap_err();
        assert_eq!(stale.kind, error::Kind::Aborted);
        assert_eq!(transaction::db::count(&mut conn).await.unwrap(), (1, 0, 0));
        assert_eq!(leg::db::count(&mut conn).await.unwrap(), 1);
        assert!(
            transaction_index::db::find_all(&mut conn, &ledger.network)
                .await
                .unwrap()
                .is_empty()
        );
        let stored = task::db::get_by_id(&mut conn, id).await.unwrap().1;
        assert_eq!((stored.attempts, stored.state), (2, None));
        balances(&mut conn, "100", "100", "100", "0").await;
        row.attempts = 2;
        row.state = Some(r#"{"txid":"current"}"#.into());
        checkpoint(&mut conn, &ledger.network, &row, id, 2, 2, async |tx| {
            ledger.record(tx, "current").await
        })
        .await
        .unwrap();
        assert_eq!(
            task::db::get_by_id(&mut conn, id).await.unwrap().1.state,
            row.state
        );
        assert_eq!(
            transaction_index::db::find_all(&mut conn, &ledger.network)
                .await
                .unwrap()[0]
                .transaction
                .id,
            "current"
        );
        balances(&mut conn, "100", "40", "40", "0").await;
    })
    .await;
}

async fn competing(db: &Db, rollback: bool) {
    let ledger = Ledger::new(db).await;
    let mut a = db.conn().await.unwrap();
    let mut b = db.conn().await.unwrap();
    ledger.fund(&mut a, "100").await;
    #[cfg(feature = "pg")]
    let pid = crate::backend_tests::pg_pid(&mut b).await;

    let (written, start) = oneshot::channel();
    let (started, contending) = oneshot::channel();
    let holder = accounting::write(&mut a, &ledger.network, async |tx| {
        ledger.record(tx, "a").await?;
        written.send(()).unwrap();
        contending.await.unwrap();
        #[cfg(feature = "pg")]
        crate::backend_tests::wait_for_waiter(tx, pid).await;
        if rollback {
            return Err(diesel::result::Error::RollbackTransaction.into());
        }
        Ok(())
    });
    let waiter = async {
        start.await.unwrap();
        let attempt = accounting::write(&mut b, &ledger.network, async |tx| {
            ledger.record(tx, "b").await
        });
        tokio::pin!(attempt);
        // Start B while A still owns its uncommitted reservation. Keep polling
        // the SAME future after A ends; do not retry a busy or failed write.
        assert!(
            std::future::poll_fn(|cx| {
                std::task::Poll::Ready(attempt.as_mut().poll(cx).is_pending())
            })
            .await
        );
        started.send(()).unwrap();
        attempt.await
    };
    let (first, second) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(holder, waiter)
    })
    .await
    .expect("reservation writers must finish without deadlock");
    let winner = if rollback {
        assert!(matches!(
            first.unwrap_err().find::<diesel::result::Error>(),
            Some(diesel::result::Error::RollbackTransaction)
        ));
        second.unwrap();
        "b"
    } else {
        first.unwrap();
        assert!(matches!(
            second.unwrap_err().find::<transaction::Refused>(),
            Some(transaction::Refused::Short)
        ));
        "a"
    };

    // No transaction, leg, or watch from the failed writer was committed.
    assert_eq!(transaction::db::count(&mut a).await.unwrap(), (1, 0, 1));
    assert_eq!(leg::db::count(&mut a).await.unwrap(), 3);
    let indexes = transaction_index::db::find_all(&mut a, &ledger.network)
        .await
        .unwrap();
    assert_eq!(indexes.len(), 1);
    assert_eq!(indexes[0].transaction.id, winner);
    let id = transaction::TransactionId::new(&ledger.network, winner).unwrap();
    let reserved = transaction::db::get(&mut a, &id).await.unwrap();
    assert_eq!(reserved.legs.len(), 2);
    assert!(
        reserved
            .legs
            .iter()
            .all(|l| l.position.is_none() && l.total.is_none())
    );
    balances(&mut a, "100", "40", "40", "0").await;
    if rollback {
        return;
    }

    ledger.mine(&mut a, 1, ledger.send(winner, 1)).await;
    let mined = transaction::db::get(&mut a, &id).await.unwrap();
    assert_eq!(mined.position, Some(1));
    assert_eq!(mined.legs.len(), 2);
    assert!(mined.legs.iter().all(|l| l.total.is_some()));
    let fee = mined.legs.iter().find(|l| l.kind == 4).unwrap();
    assert_eq!(fee.amount_usd, Some("-1.23456789".parse().unwrap()));
    balances(&mut a, "100", "40", "40", "0").await;

    blocks::delete_from(&mut a, &ledger.network, 1)
        .await
        .unwrap();
    let pending = transaction::db::get(&mut a, &id).await.unwrap();
    assert_eq!(pending.position, None);
    assert_eq!(pending.legs.len(), 2);
    assert!(
        pending
            .legs
            .iter()
            .all(|l| l.block.is_none() && l.total.is_none() && l.amount_usd.is_none())
    );
    assert_eq!(
        transaction_index::db::get(&mut a, &id).await.unwrap().found,
        None
    );
    balances(&mut a, "100", "40", "40", "0").await;

    ledger.mine(&mut a, 1, ledger.send(winner, 1)).await;
    ledger.line(&mut a, 1).await;
    balances(&mut a, "40", "40", "40", "60").await;
    let index = wallet_index::db::get_at_tip(&mut a, ALICE).await.unwrap();
    assert_eq!(index.balance_confirmed_received.as_deref(), Some("100"));
}

async fn balances(conn: &mut Conn, confirmed: &str, spendable: &str, pending: &str, sent: &str) {
    let index = wallet_index::db::get_at_tip(conn, ALICE).await.unwrap();
    assert_eq!(index.balance_confirmed.as_deref(), Some(confirmed));
    assert_eq!(
        index.balance_confirmed_spendable.as_deref(),
        Some(spendable)
    );
    assert_eq!(index.balance_pending.as_deref(), Some(pending));
    assert_eq!(index.balance_confirmed_sent.as_deref(), Some(sent));
}

#[tokio::test]
async fn competing_reservations_stay_held_through_mining_and_reorg() {
    with_db(async |db| competing(db, false).await).await;
}

#[tokio::test]
async fn rolling_back_the_first_reservation_releases_funds_for_the_waiter() {
    with_db(async |db| competing(db, true).await).await;
}

#[tokio::test]
async fn confirmed_usd_sums_price_each_leg_and_rewind_on_reorg() {
    async fn usd(conn: &mut Conn, received: &str, sent: &str) {
        let wallet = wallet_index::db::get_at_tip(conn, ALICE).await.unwrap();
        assert_eq!(
            wallet.balance_confirmed_received_usd.as_deref(),
            Some(received)
        );
        assert_eq!(wallet.balance_confirmed_sent_usd.as_deref(), Some(sent));
    }

    with_db(async |db| {
        let ledger = Ledger::new(db).await;
        let mut conn = db.conn().await.unwrap();
        ledger.fund(&mut conn, "99").await;
        // 99 units at 1.234567891 USD. Displayed amounts trim trailing zeros.
        usd(&mut conn, "122.2222212", "0").await;
        let mut send = ledger.send("send-with-change", 1);
        send.legs.push(Leg::Received {
            address: ledger.watch.address.clone(),
            asset: ledger.watch.asset.clone(),
            amount: Decimal::from(1),
            coin: None,
        });
        ledger.mine(&mut conn, 1, send).await;
        usd(&mut conn, "122.2222212", "0").await; // above the confirmed line
        ledger.line(&mut conn, 1).await;
        // Receipts 99 + 1, debits 59 + 1. Pricing the sums instead would
        // give 123.45678910 and 74.07407346: both $0.00000001 too high.
        usd(&mut conn, "123.45678909", "74.07407345").await;
        blocks::delete_from(&mut conn, &ledger.network, 1)
            .await
            .unwrap();
        usd(&mut conn, "122.2222212", "0").await;
    })
    .await;
}

#[tokio::test]
async fn large_and_fractional_adjustments_preserve_received_totals() {
    const FUNDS: &str = "36893488147419103233";
    const SMALL: &str = "0.000000000000000001";
    with_db(async |db| {
        let ledger = Ledger::new(db).await;
        let mut conn = db.conn().await.unwrap();
        ledger.fund(&mut conn, FUNDS).await;
        balances(&mut conn, FUNDS, FUNDS, FUNDS, "0").await;
        ledger.line(&mut conn, 1).await;
        let stores = Stores::new(db.clone(), ledger.candles);
        let holding = Holding {
            position: 1,
            amount: SMALL.parse().unwrap(),
        };
        let stale = stores.settle(&ledger.watch, &holding).await.unwrap_err();
        assert_eq!(stale.kind, error::Kind::Aborted);
        let fresh = stores
            .find_all(&ledger.network)
            .await
            .unwrap()
            .pop()
            .unwrap();
        stores.settle(&fresh, &holding).await.unwrap();
        balances(&mut conn, SMALL, SMALL, SMALL, "0").await;
        let index = wallet_index::db::get_at_tip(&mut conn, ALICE)
            .await
            .unwrap();
        assert_eq!(index.balance_confirmed_received.as_deref(), Some(FUNDS));
        let page = leg::db::find_page(
            &mut conn,
            ALICE,
            dsql::Page {
                after: None,
                limit: 1,
            },
        )
        .await
        .unwrap();
        let adjustment = &page[0].leg;
        assert!(adjustment.block.is_none() && adjustment.transaction.is_none());
        assert_eq!(
            adjustment.amount,
            "-36893488147419103232.999999999999999999".parse().unwrap()
        );
    })
    .await;
}

#[tokio::test]
async fn replacement_checks_fees_atomically_and_refusal_restores_the_original() {
    with_db(async |db| {
        let ledger = Ledger::new(db).await;
        let network = &ledger.network;
        let mut conn = db.conn().await.unwrap();
        ledger.fund(&mut conn, "100").await;
        accounting::write(&mut conn, network, async |tx| {
            ledger.record(tx, "original").await
        })
        .await
        .unwrap();
        let id = transaction::TransactionId::new(network, "original").unwrap();
        let mut original = transaction::db::get(&mut conn, &id).await.unwrap();
        let (mut expensive, watch) = ledger.pending("too-expensive", 42); // 59 + 42 > 100
        let failure = accounting::write(&mut conn, network, async |tx| {
            payments::replace(tx, &id, &mut expensive, &watch).await
        })
        .await
        .unwrap_err();
        assert!(matches!(
            failure.find::<transaction::Refused>(),
            Some(transaction::Refused::Short)
        ));
        balances(&mut conn, "100", "40", "40", "0").await;
        assert_eq!(
            transaction_index::db::find_all(&mut conn, network)
                .await
                .unwrap()
                .len(),
            1
        );

        let (mut bump, watch) = ledger.pending("bump", 11); // 70 replaces 60
        accounting::write(&mut conn, network, async |tx| {
            payments::replace(tx, &id, &mut bump, &watch).await
        })
        .await
        .unwrap();
        balances(&mut conn, "100", "30", "30", "0").await;
        assert_eq!(transaction::db::count(&mut conn).await.unwrap(), (1, 0, 1));
        assert_eq!(
            transaction_index::db::find_all(&mut conn, network)
                .await
                .unwrap()
                .len(),
            2
        );

        accounting::write(&mut conn, network, async |tx| {
            payments::restore(tx, &mut original, &bump.id).await
        })
        .await
        .unwrap();
        balances(&mut conn, "100", "40", "40", "0").await;
        let watches = transaction_index::db::find_all(&mut conn, network)
            .await
            .unwrap();
        assert_eq!(watches.len(), 1);
        assert_eq!(watches[0].transaction.id, "original");
        assert_eq!(
            transaction::db::get(&mut conn, &id)
                .await
                .unwrap()
                .legs
                .len(),
            2
        );
    })
    .await;
}
