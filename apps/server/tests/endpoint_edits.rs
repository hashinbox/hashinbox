//! Contending writers for a network initially without nodes.
use std::time::Duration;

use crate::{
    backend_tests::with_db,
    db::Db,
    models::{Route, Routes, RpcEndpoints, endpoint, endpoint_route, endpoint_stats, network},
};
use dsql::prelude::SimpleAsyncConnection as _;
use tokio::sync::oneshot;

async fn competing_edits(db: &Db, append: bool) {
    let mut a = db.conn().await.unwrap();
    let mut b = db.conn().await.unwrap();
    a.batch_execute("INSERT INTO network (chain, network, testnet, enabled, block_time_ms, confirmations) VALUES ('ethereum','private',TRUE,TRUE,1000,8)")
        .await.unwrap();
    let network = base::Network::new(base::Chain::new("ethereum"), "private");
    let kept = rpc::Endpoint::new("https://kept.invalid");
    let old = rpc::Endpoint::new("https://old.invalid");
    let new = rpc::Endpoint::new("https://new.invalid");
    let first = RpcEndpoints::new(vec![kept.clone(), old.clone()]);
    let second = RpcEndpoints::new(vec![new.clone(), kept.clone()]);
    #[cfg(feature = "pg")]
    let pid = crate::backend_tests::pg_pid(&mut b).await;

    let (written, start) = oneshot::channel();
    let (started, contending) = oneshot::channel();
    let holder = dsql::begin(&mut a, async |tx| {
        endpoint::db::upsert(tx, &network, &first).await?;
        let ids = network::db::get(tx, &network).await?.endpoints.ids();
        let route = Route {
            method: "eth_call".to_owned(),
            endpoint_ids: vec![ids[0]],
        };
        endpoint_route::db::update(tx, &ids, &Routes::new(vec![route.clone()])).await?;
        endpoint_stats::db::add_call(tx, ids[0], true, 42).await?;
        written.send(()).unwrap();
        contending.await.unwrap();
        #[cfg(feature = "pg")]
        crate::backend_tests::wait_for_waiter(tx, pid).await;
        Ok::<_, error::Error>((ids[0], route))
    });
    let waiter = async {
        start.await.unwrap();
        started.send(()).unwrap();
        if append {
            endpoint::db::modify(&mut b, &network, |current| {
                let mut nodes = current.urls();
                nodes.push(new.clone());
                Ok(RpcEndpoints::new(nodes))
            })
            .await
        } else {
            endpoint::db::upsert(&mut b, &network, &second).await
        }
    };
    let (first_write, second_write) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(holder, waiter)
    })
    .await
    .expect("the two writers should finish");
    let (kept_id, route) = first_write.unwrap();
    second_write.unwrap();

    let stored = network::db::get(&mut a, &network).await.unwrap();
    let expected = if append {
        vec![kept.clone(), old, new]
    } else {
        second.nodes().to_vec()
    };
    assert_eq!(stored.endpoints.urls(), expected);
    assert_eq!(stored.routes, [route]);
    let retained = stored
        .endpoints
        .iter()
        .find(|node| node.url == kept)
        .unwrap();
    assert_eq!(retained.id, kept_id);
    assert_eq!(
        (
            retained.stats.calls,
            retained.stats.failed_calls,
            retained.stats.updated_at
        ),
        (1, 1, 42)
    );
}

#[tokio::test]
async fn waiting_replacement_writes_one_complete_ordered_list() {
    with_db(async |db| competing_edits(db, false).await).await;
}

#[tokio::test]
async fn waiting_append_reads_the_preceding_edit() {
    with_db(async |db| competing_edits(db, true).await).await;
}
