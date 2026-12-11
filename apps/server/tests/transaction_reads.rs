//! Transaction reads: preserve parent and leg order, batch size and snapshot.
use base::{Address, Chain, Network, TransactionState, testing::fixtures};
use diesel::connection::{Instrumentation, InstrumentationEvent};
use dsql::{
    Conn, Keyed as _, Page,
    prelude::{AsyncConnection as _, SimpleAsyncConnection as _},
};

use super::with_db;
use crate::models::{
    Block, block,
    transaction::{self, Transaction},
};

fn page(after: Option<transaction::Key>, limit: i64) -> Page<transaction::Key> {
    Page { after, limit }
}

fn ids(rows: &[Transaction]) -> Vec<&str> {
    rows.iter().map(|t| t.txid.as_str()).collect()
}

async fn watch_alice(conn: &mut Conn) -> Network {
    conn.batch_execute("INSERT INTO wallet (id,chain,network,address) VALUES ('bitcoin.regtest.alice','bitcoin','regtest','alice');
            INSERT INTO wallet_index (id,wallet_id,asset,requested_from,birthday,state)
            VALUES ('bitcoin.regtest.alice.native','bitcoin.regtest.alice','native',0,0,0);").await.unwrap();
    Network::new(Chain::new("bitcoin"), "regtest")
}

/// On a single model call, the first SELECT loads the parents. Observe
/// subsequent SELECTs on only this connection, before they execute.
fn after_parent_select(conn: &mut Conn, mut run: impl FnMut(&str) + Send + 'static) {
    let mut saw_parent_query = false;
    conn.set_instrumentation(move |event: InstrumentationEvent<'_>| {
        if let InstrumentationEvent::StartQuery { query, .. } = event {
            let sql = query.to_string();
            if sql.starts_with("SELECT ") {
                if saw_parent_query {
                    run(&sql);
                }
                saw_parent_query = true;
            }
        }
    });
}

#[tokio::test]
async fn tied_pages_keep_empty_parents_and_child_order() {
    with_db(check).await;
}

async fn check(db: &crate::db::Db) {
    let mut conn = db.conn().await.unwrap();
    let network = watch_alice(&mut conn).await;
    let empty = fixtures::payment(&network, "a", "unwatched", 1, None);
    // Self-transfer: the signed take is zero. The pending recorded legs
    // are still distinct and preserve their original indices, not insertion order.
    let both = fixtures::payment(
        &network,
        "b",
        "alice",
        5,
        Some(("alice", fixtures::coin(&network, "utxo", 0))),
    );
    for mut tx in [empty, both] {
        tx.state = TransactionState::Pending;
        tx.order = None;
        let mut row = Transaction::try_from(&tx).unwrap();
        row.legs.reverse();
        transaction::db::insert_pending(&mut conn, &mut row, 4)
            .await
            .unwrap();
    }
    let mined = ["m", "n"].map(|id| fixtures::payment(&network, id, "unwatched", 1, None));
    let mut block = Block::try_from(&fixtures::block(&network, 0, 0, mined.into())).unwrap();
    block::db::insert(&mut conn, &mut block).await.unwrap();
    for tx in &block.transactions {
        transaction::db::upsert(&mut conn, tx).await.unwrap();
    }

    let first = transaction::db::find_page(&mut conn, &network, page(None, 1))
        .await
        .unwrap();
    assert_eq!(ids(&first), ["b"]);
    let children = &first[0].legs;
    assert_eq!(
        children
            .iter()
            .map(|l| (l.leg_index, l.kind))
            .collect::<Vec<_>>(),
        [(0, 0), (1, 1)]
    );
    let rest = transaction::db::find_page(&mut conn, &network, page(Some(first[0].key()), 5))
        .await
        .unwrap();
    assert_eq!(ids(&rest), ["a", "n", "m"]);
    assert!(rest.iter().all(|t| t.legs.is_empty()));
    assert_eq!(
        transaction::db::get(&mut conn, &first[0].id)
            .await
            .unwrap()
            .legs,
        *children
    );
    let sender = Address::new(network.clone(), "alice");
    assert_eq!(
        ids(&transaction::db::find_sent_by(&mut conn, &sender)
            .await
            .unwrap()),
        ["b"]
    );
    let pending =
        transaction::db::find_pending_page(&mut conn, &network, page(Some(rest[0].key()), 1))
            .await
            .unwrap();
    assert_eq!(ids(&pending), ["b"]);
    let mined =
        transaction::db::find_by_block_page(&mut conn, &block.id, page(Some(rest[2].key()), 1))
            .await
            .unwrap();
    assert_eq!(ids(&mined), ["n"]);
}

#[tokio::test]
async fn unbounded_sender_read_batches_real_leg_queries() {
    with_db(async |db| {
        let mut conn = db.conn().await.unwrap();
        let sender = Address::new(watch_alice(&mut conn).await, "alice");
        let bytes = dsql::choose!([sqlite] => "X'00'", [pg] => "decode('00','hex')");
        // Just over one batch, with no giant fixture at the engine's bind limit.
        conn.batch_execute(&format!(
            r#"
            WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i < 500)
            INSERT INTO "transaction" (id,chain,network,txid,state,bytes,broadcasted_at)
                SELECT 'bitcoin.regtest.tx' || i,'bitcoin','regtest','tx' || i,0,{bytes},i FROM n;
            WITH legs(i) AS (VALUES (1),(0))
            INSERT INTO leg (id,"transaction",leg_index,kind,address,asset,amount,wallet_index_id)
                SELECT id || '.' || i,id,i,i,'alice','native','1','bitcoin.regtest.alice.native'
                FROM "transaction" CROSS JOIN legs;"#
        ))
        .await
        .unwrap();

        let (record, observed) = std::sync::mpsc::channel();
        after_parent_select(&mut conn, move |query| {
            // SQLite binds one ? per parent; PG binds an array of parent ids.
            record
                .send(dsql::choose!(
                    [sqlite] => query.matches('?').count(),
                    [pg] => query.matches("bitcoin.regtest.tx").count(),
                ))
                .unwrap();
        });
        let mut sent = transaction::db::find_sent_by(&mut conn, &sender)
            .await
            .unwrap();
        conn.set_instrumentation(None::<Box<dyn Instrumentation>>);
        assert_eq!(observed.try_iter().collect::<Vec<_>>(), [500, 1]);
        assert_eq!(sent.len(), 501);
        sent.sort_by_key(|t| t.broadcasted_at); // find_sent_by has no ordering contract
        for (i, tx) in sent.iter().enumerate() {
            assert_eq!(tx.txid, format!("tx{i}"));
            assert_eq!(
                tx.legs.iter().map(|l| l.leg_index).collect::<Vec<_>>(),
                [0, 1]
            );
            assert!(
                tx.legs
                    .iter()
                    .all(|l| l.transaction.as_ref() == Some(&tx.id))
            );
        }
        let rows = transaction::db::find_page(&mut conn, &sender.network, page(None, 501))
            .await
            .unwrap();
        assert_eq!(
            ids(&rows),
            sent.iter()
                .rev()
                .map(|t| t.txid.as_str())
                .collect::<Vec<_>>()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_keeps_mined_parent_and_legs_across_a_committed_reorg() {
    with_db(async |db| {
        let mut reader = db.conn().await.unwrap();
        let mut writer = db.conn().await.unwrap();
        let network = watch_alice(&mut writer).await;
        let payment = fixtures::payment(&network, "incoming", "alice", 7, None);
        let block = fixtures::block(&network, 0, 0, vec![payment]);
        let run = fixtures::run(&network, vec![block]);
        crate::usecase::blocks::keep(&mut writer, &run, &Default::default())
            .await
            .unwrap();

        // Diesel instrumentation is synchronous. Commit on the second connection
        // *before* the reader issues the leg SQL, after it already has the page.
        let fork = network.clone();
        after_parent_select(&mut reader, move |_| {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(crate::usecase::blocks::delete_from(&mut writer, &fork, 0))
                    .unwrap();
            });
        });
        let rows = transaction::db::find_page(&mut reader, &network, page(None, 10))
            .await
            .unwrap();
        reader.set_instrumentation(None::<Box<dyn Instrumentation>>);
        assert_eq!(ids(&rows), ["incoming"]);
        assert_eq!(rows[0].position, Some(0));
        let [leg] = &rows[0].legs[..] else {
            panic!("the mined leg disappeared from the page")
        };
        assert_eq!(leg.block, rows[0].block);
        assert_eq!(leg.amount, 7_u64.into());
        assert!(
            transaction::db::find_page(&mut reader, &network, page(None, 10))
                .await
                .unwrap()
                .is_empty(),
            "the reorg must already be committed"
        );
    })
    .await;
}
