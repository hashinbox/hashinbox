//! Non-queue business reads and writes on the migrated application databases.
#[path = "endpoint_edits.rs"]
mod endpoint_edits;

use super::with_db;
use crate::models::{LogFilter, RpcEndpoints, endpoint, endpoint_stats, log, network, trigger_run};
use dsql::{Page, prelude::SimpleAsyncConnection as _};

#[tokio::test]
async fn run_pages_keep_empty_parents_and_original_job_order_after_pruning() {
    with_db(async |db| {
        let mut conn = db.conn().await.unwrap();
        conn.batch_execute(r#"INSERT INTO q (id,topic,kind,status,run_at,attempts,input,created_at,updated_at) VALUES
            (17,'a','broadcast',2,0,1,'{}',0,0),(18,'b','broadcast',3,0,1,'{}',0,0);
            INSERT INTO "trigger" (id,chain,network,group_id,selector,"check",action,enabled,created_at,updated_at)
            VALUES ('r','ethereum','mainnet','g','{}','{}','{}',TRUE,0,0);
            INSERT INTO trigger_run (id,"trigger",started_at,jobs,stats) VALUES
            ('r.10','r',10,'["999"]','{}'),('r.20','r',20,'["18","999","17"]','{"selected":3,"kept":3,"checked":true,"jobs":3}');"#).await.unwrap();
        let first = trigger_run::db::find_page(&mut conn, "r", Page { limit: 1, after: None }).await.unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].stats.jobs, 3);
        assert_eq!(first[0].jobs.iter().map(|j| j.id).collect::<Vec<_>>(), [18, 17]);
        assert_eq!(first[0].outcome(), Some(trigger_run::RunOutcome::Mixed));
        let next = trigger_run::db::find_page(&mut conn, "r", Page { limit: 1, after: Some(first[0].started_at) }).await.unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].started_at, 10);
        assert!(next[0].jobs.is_empty());
    }).await;
}

#[tokio::test]
async fn pruning_keeps_newest_for_each_job_network_and_null_network() {
    with_db(async |db| {
        let mut conn = db.conn().await.unwrap();
        conn.batch_execute("INSERT INTO q (id,topic,kind,status,run_at,attempts,input,created_at,updated_at) VALUES
            (17,'a','broadcast',2,0,1,'{}',0,0);
            INSERT INTO log (id,at,level,target,fields,chain,network,job_id) VALUES
            (1,1,'info','x','{}',NULL,NULL,NULL),(4,1,'info','x','{}',NULL,NULL,NULL),
            (2,1,'info','x','{}','ethereum','mainnet',NULL),(5,1,'info','x','{}','ethereum','mainnet',NULL),
            (3,1,'info','x','{}','ethereum','mainnet',17),(6,1,'info','x','{}','ethereum','mainnet',17);").await.unwrap();
        assert_eq!(log::db::delete_beyond_per_job(&mut conn, 1).await.unwrap(), 1);
        assert_eq!(log::db::delete_jobless_beyond_per_network(&mut conn, 1).await.unwrap(), 2);
        let rows = log::db::find_page(&mut conn, &LogFilter::default(), Page { after: None, limit: 10 }).await.unwrap();
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), [6,5,4]);
    }).await;
}

#[tokio::test]
async fn editing_nodes_keeps_their_counters_and_creates_missing_stats_atomically() {
    with_db(async |db| {
        let mut conn = db.conn().await.unwrap();
        let network = base::Network::new(base::Chain::new("ethereum"), "mainnet");
        let original = network::db::get(&mut conn, &network).await.unwrap();
        let first = &original.endpoints[0];
        let nodes = RpcEndpoints::new(vec![
            rpc::Endpoint::new("https://example.invalid"),
            first.url.clone(),
        ]);
        dsql::begin(&mut conn, async |tx| {
            endpoint_stats::db::add_call(tx, first.id, true, 42).await?;
            endpoint::db::upsert(tx, &network, &nodes).await
        })
        .await
        .unwrap();
        let changed = network::db::get(&mut conn, &network).await.unwrap();
        assert_eq!(changed.endpoints.urls(), nodes.nodes());
        assert_eq!(changed.endpoints[0].stats.calls, 0);
        assert_eq!(changed.endpoints[1].id, first.id);
        assert_eq!(changed.endpoints[1].stats.calls, 1);
        assert_eq!(changed.endpoints[1].stats.failed_calls, 1);
        assert_eq!(changed.endpoints[1].stats.updated_at, 42);

        let rejected: error::Result<()> = dsql::begin(&mut conn, async |tx| {
            let other = RpcEndpoints::new(vec![rpc::Endpoint::new("https://other.invalid")]);
            endpoint::db::upsert(tx, &network, &other).await?;
            Err(diesel::result::Error::RollbackTransaction.into())
        })
        .await;
        assert!(rejected.is_err());
        let kept = network::db::get(&mut conn, &network).await.unwrap();
        assert_eq!(kept.endpoints.ids(), changed.endpoints.ids());
        assert_eq!(kept.endpoints[1].stats, changed.endpoints[1].stats);
    })
    .await;
}
