//! Overlap two actual application writers; do not wrap either in a test transaction.

use diesel::connection::InstrumentationEvent;
use std::{sync::mpsc, time::Duration};

use super::{ALICE, Ledger, with_db};
use crate::{
    db::Db,
    models::{leg, wallet_index},
    usecase::{blocks, sdk::Stores},
};
use base::{
    Holding, WalletIndexStore as _,
    testing::fixtures::{block, header, payment, run},
};
use dsql::{Conn, prelude::*};
use tokio::sync::oneshot;

/// Diesel emits this event after the last mutation but before sending COMMIT.
/// The keep runs on a blocking worker, not the executor driving the contender.
fn pause_before_commit(conn: &mut Conn) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (ready, written) = oneshot::channel();
    let (release, go) = mpsc::channel();
    let mut ready = Some(ready);
    conn.set_instrumentation(move |event: InstrumentationEvent<'_>| {
        if matches!(event, InstrumentationEvent::CommitTransaction { .. })
            && let Some(ready) = ready.take()
        {
            ready.send(()).unwrap();
            go.recv_timeout(Duration::from_secs(10))
                .expect("second writer must observe the held lock");
        }
    });
    (written, release)
}

#[tokio::test]
async fn keep_wins_over_concurrent_settle_and_retry_uses_committed_history() {
    with_db(keep_vs_settle).await;
}

async fn keep_vs_settle(db: &Db) {
    let ledger = Ledger::new(db).await;
    let mut keeper = db.conn().await.unwrap();
    ledger.fund(&mut keeper, "100").await;
    ledger.line(&mut keeper, 3).await;
    let network = &ledger.network;
    let stores = Stores::new(db.clone(), ledger.candles.clone());

    // This private pool has exactly one other open connection; return it
    // for Stores::settle. Bound its DB wait, not the Rust future: the DB
    // must report a lock conflict from the real operation.
    let mut contender = db.conn().await.unwrap();
    #[cfg(feature = "sqlite")]
    contender
        .batch_execute("PRAGMA busy_timeout = 0")
        .await
        .unwrap();
    #[cfg(feature = "pg")]
    contender
        .batch_execute("SET statement_timeout = '400ms'")
        .await
        .unwrap();
    drop(contender);

    let (written, release) = pause_before_commit(&mut keeper);
    let blocks = run(
        network,
        vec![
            block(
                network,
                1,
                0,
                vec![payment(network, "first", "alice", 20, None)],
            ),
            block(
                network,
                2,
                0,
                vec![payment(network, "second", "alice", 7, None)],
            ),
        ],
    );
    let keep = tokio::task::spawn_blocking(move || {
        tokio::runtime::Handle::current()
            .block_on(blocks::keep_run(
                &mut keeper,
                &blocks,
                &ledger.candles,
                blocks::Tip::Observed(Some(&header(0, 0))),
            ))
            .unwrap();
    });
    written.await.unwrap();
    // Still sees progress at 0, although keep has written through 2.
    let stale = stores.find_all(network).await.unwrap().pop().unwrap();
    assert_eq!(stale.progress.indexed_at, Some(0));
    let old_holding = Holding {
        position: 1,
        amount: 101.into(),
    };
    let busy = stores.settle(&stale, &old_holding).await.unwrap_err();
    assert_eq!(busy.kind, error::Kind::Unavailable, "{busy:#}");
    #[cfg(feature = "sqlite")]
    assert!(matches!(busy.find::<diesel::result::Error>(),
            Some(diesel::result::Error::DatabaseError(_, info)) if info.message() == "database is locked"));
    #[cfg(feature = "pg")]
    {
        // A timeout from a later row mutation is not success: both
        // writers must enter through the accounting boundary.
        assert_eq!(busy.message, "could not acquire accounting lock");
        assert!(matches!(busy.find::<diesel::result::Error>(),
                Some(diesel::result::Error::DatabaseError(_, info)) if info.message().contains("statement timeout")));
        db.conn()
            .await
            .unwrap()
            .batch_execute("RESET statement_timeout")
            .await
            .unwrap();
    }
    release.send(()).unwrap();
    keep.await.unwrap();

    // The exact observation that lost must not rewind progress or append
    // a backdated adjustment based on the pre-keep total of 100.
    let aborted = stores.settle(&stale, &old_holding).await.unwrap_err();
    assert_eq!(aborted.kind, error::Kind::Aborted);
    let fresh = stores.find_all(network).await.unwrap().pop().unwrap();
    assert_eq!((fresh.birthday, fresh.progress.indexed_at), (0, Some(2)));
    let holding = Holding {
        position: 3,
        amount: 150.into(),
    };
    assert!(stores.settle(&fresh, &holding).await.unwrap());

    let mut conn = db.conn().await.unwrap();
    let wallet = wallet_index::db::get_at_tip(&mut conn, ALICE)
        .await
        .unwrap();
    assert_eq!((wallet.birthday, wallet.indexed_through), (3, Some(3)));
    assert_eq!(wallet.balance_confirmed.as_deref(), Some("150"));
    assert_eq!(wallet.balance_confirmed_received.as_deref(), Some("127"));
    let legs = leg::db::find_page(
        &mut conn,
        ALICE,
        dsql::Page {
            after: None,
            limit: 10,
        },
    )
    .await
    .unwrap();
    let history = legs
        .into_iter()
        .rev()
        .map(|m| {
            let l = m.leg;
            (
                l.position.unwrap(),
                l.seq.unwrap(),
                l.amount,
                l.total.unwrap(),
                l.kind,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        history,
        [
            (0, 1, 100.into(), 100.into(), 0),
            (1, 2, 20.into(), 120.into(), 0),
            (2, 3, 7.into(), 127.into(), 0),
            (3, 4, 23.into(), 150.into(), leg::ADJUSTMENT),
        ]
    );
}
