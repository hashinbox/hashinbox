//! Planner regression checks. The explained AST is the same one loaded by
//! the application, including its binds. Neither planner is forced.

use diesel::query_builder::{AstPass, Query, QueryFragment, QueryId};
use dsql::{Backend, Conn, Page, prelude::*};

use crate::models::{
    LogFilter, block, endpoint_failure, leg, log, transaction, trigger, trigger_run, user,
    user_key, wallet,
};

struct Explain<Q>(Q);

impl<Q> Query for Explain<Q> {
    type SqlType = diesel::sql_types::Untyped;
}

impl<Q> QueryId for Explain<Q> {
    type QueryId = ();
    const HAS_STATIC_QUERY_ID: bool = false;
}

impl<Q: QueryFragment<Backend>> QueryFragment<Backend> for Explain<Q> {
    fn walk_ast<'b>(&'b self, mut out: AstPass<'_, 'b, Backend>) -> diesel::QueryResult<()> {
        out.unsafe_to_cache_prepared();
        out.push_sql(dsql::choose!(
            [sqlite] => "EXPLAIN QUERY PLAN ",
            [pg] => "EXPLAIN (FORMAT JSON) ",
        ));
        self.0.walk_ast(out.reborrow())
    }
}

/// Per relation access, retain only the actual search conditions. An index's
/// name, an executor Filter, or a bitmap heap Recheck Cond is not a seek.
#[derive(Debug)]
struct Plan {
    searches: Vec<(String, String)>,
    sort: bool,
    detail: String,
}

impl Plan {
    fn searches_on(&self, relation: &str, columns: &[&str]) -> bool {
        let mut accesses = self
            .searches
            .iter()
            .filter(|(name, _)| name == relation)
            .peekable();
        accesses.peek().is_some()
            && accesses.all(|(_, cond)| {
                columns.iter().all(|col| {
                    // Omit quoted data; match entire identifiers, not substrings
                    // (e.g. id vs wallet_id). SQLite spells INTEGER PRIMARY KEY rowid.
                    cond.split('\'')
                        .step_by(2)
                        .flat_map(|s| s.split(|c: char| !c.is_ascii_alphanumeric() && c != '_'))
                        .any(|word| {
                            word == *col
                                || (cfg!(feature = "sqlite") && *col == "id" && word == "rowid")
                        })
                })
            })
    }

    #[track_caller]
    fn page(&self, relation: &str, group: &[&str], deep: bool, cursor: &[&str], ordered: bool) {
        let required = if deep {
            [group, cursor].concat()
        } else {
            group.to_vec()
        };
        assert!(
            self.searches_on(relation, &required),
            "missing {relation} search on {required:?}: {}",
            self.detail
        );
        assert!(
            !ordered || !self.sort,
            "unexpected page sort: {}",
            self.detail
        );
    }
}

async fn explain<Q: QueryFragment<Backend> + Send>(conn: &mut Conn, query: Q) -> Plan {
    #[cfg(feature = "sqlite")]
    {
        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::Text)]
            detail: String,
        }
        let rows = Explain(query).load::<Row>(conn).await.unwrap();
        let plan: Vec<_> = rows.into_iter().map(|r| r.detail).collect();
        let searches = plan
            .iter()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let kind = words.next()?;
                let relation = words.next()?;
                let cond = match kind {
                    "SEARCH" => line
                        .split_once(" (")
                        .map(|(_, cond)| cond)
                        .unwrap_or_default(),
                    "SCAN" => "", // Only accepted for a genuinely unrestricted first page.
                    _ => return None,
                };
                Some((relation.to_owned(), cond.to_owned()))
            })
            .collect();
        Plan {
            searches,
            sort: plan.iter().any(|line| line.contains("TEMP B-TREE")),
            detail: plan.join("\n"),
        }
    }
    #[cfg(feature = "pg")]
    {
        use serde_json::Value;

        #[derive(QueryableByName)]
        struct Row {
            #[diesel(sql_type = diesel::sql_types::Json, column_name = "QUERY PLAN")]
            plan: Value,
        }
        let Row { plan } = Explain(query).get_result::<Row>(conn).await.unwrap();
        let mut pending = vec![&plan[0]["Plan"]];
        let mut searches = Vec::new();
        let mut sort = false;
        while let Some(node) = pending.pop() {
            let kind = node["Node Type"].as_str().expect("plan node");
            if let Some(relation) = node["Alias"].as_str() {
                let mut conds = Vec::new();
                if matches!(kind, "Index Scan" | "Index Only Scan") {
                    conds.extend(node["Index Cond"].as_str());
                } else if kind == "Bitmap Heap Scan" {
                    // Bitmap index nodes have no relation/alias of their own.
                    let mut bitmap = vec![node];
                    while let Some(b) = bitmap.pop() {
                        match b["Node Type"].as_str() {
                            Some("Bitmap Index Scan") => conds.extend(b["Index Cond"].as_str()),
                            Some("Bitmap Heap Scan" | "BitmapAnd" | "BitmapOr") => {
                                bitmap.extend(b["Plans"].as_array().into_iter().flatten())
                            }
                            _ => (),
                        }
                    }
                }
                searches.push((relation.to_owned(), conds.join(" ")));
            }
            sort |= kind.contains("Sort");
            pending.extend(node["Plans"].as_array().into_iter().flatten());
        }
        Plan {
            searches,
            sort,
            detail: plan.to_string(),
        }
    }
}

fn page<K>(after: Option<K>) -> Page<K> {
    Page { after, limit: 10 }
}

/// Mixed pending/mined history, many networks, repeated timestamps and
/// multiple wallets sharing tags. Give the default planner a real choice.
async fn seed(conn: &mut Conn) {
    let byte = dsql::choose!([sqlite] => "X'00'", [pg] => "decode('00','hex')");
    let bytes = dsql::choose!([sqlite] => "CAST(i AS BLOB)", [pg] => "convert_to(i::text, 'UTF8')");
    let hex = dsql::choose!([sqlite] => "lower(hex(hash))", [pg] => "encode(hash, 'hex')");
    conn.batch_execute(&format!(
        r#"
        CREATE TEMP TABLE samples AS
        WITH RECURSIVE nums(i) AS (
            SELECT 0 UNION ALL SELECT i+1 FROM nums WHERE i < 4095
        ) SELECT i, 'n' || (i % 16) AS net FROM nums;
        INSERT INTO block (id, chain, network, hash, position, height)
            SELECT 'bitcoin.' || net || '.00', 'bitcoin', net, {byte}, 1, 1
            FROM samples WHERE i < 16;
        INSERT INTO block (id, chain, network, hash, position, height)
            SELECT 'bitcoin.' || net || '.' || {hex}, 'bitcoin', net, hash, i, i
            FROM (SELECT net, i, {bytes} AS hash FROM samples WHERE i >= 16) numbered;
        INSERT INTO "transaction" (id, block, chain, network, txid, "order", state, bytes, broadcasted_at, position)
            SELECT 'bitcoin.' || net || '.tx' || i,
                   CASE WHEN (i/16)%2 = 0 THEN 'bitcoin.' || net || '.00' END,
                   'bitcoin', net, 'tx' || i, CASE WHEN (i/16)%2 = 0 THEN i/32 END,
                   CASE WHEN (i/16)%2 = 0 THEN 1 ELSE 0 END, {byte},
                   CASE WHEN (i/16)%2 = 1 THEN i/64 END,
                   CASE WHEN (i/16)%2 = 0 THEN 1 END
            FROM samples;
        INSERT INTO wallet (id, chain, network, address, tags)
            SELECT 'bitcoin.' || net || '.a' || i, 'bitcoin', net, 'a' || i,
                   '["tag' || (i%1024) || '"]' FROM samples;
        INSERT INTO wallet_tag (wallet_id, tag)
            SELECT 'bitcoin.' || net || '.a' || i, 'tag' || (i%1024) FROM samples;
        INSERT INTO wallet_index (id, wallet_id, asset, requested_from, birthday, state)
            SELECT id || '.native', id, 'native', 0, 0, 0 FROM wallet;
        INSERT INTO leg (id, block, "transaction", leg_index, kind, address, asset, amount,
                         wallet_index_id, position, seq, total, total_received, total_sent)
            SELECT t.id || '.0', t.block, t.id, 0, 0, 'a' || (i%16), 'native', '1',
                   'bitcoin.' || net || '.a' || (i%16) || '.native', 1, i/32+1, i/32+1, i/32+1, '0'
            FROM samples JOIN "transaction" t ON t.id = 'bitcoin.' || net || '.tx' || i
            WHERE t.block IS NOT NULL;
        INSERT INTO "trigger" (id, chain, network, group_id, selector, "check", action, enabled, created_at, updated_at)
            SELECT 'rule' || i, 'bitcoin', net, 'group', '{{}}', '{{}}', '{{}}', TRUE, 0, 0
            FROM samples;
        INSERT INTO trigger_run (id, "trigger", started_at, jobs, stats)
            SELECT 'rule' || (i%16) || '.' || i, 'rule' || (i%16), i, '[]', '{{}}' FROM samples;
        INSERT INTO network (chain, network, testnet, enabled, block_time_ms, confirmations)
            SELECT 'bitcoin', 'n' || i, TRUE, TRUE, 1000, 6 FROM samples WHERE i < 128;
        INSERT INTO q (id, topic, kind, status, run_at, attempts, input, created_at, updated_at)
            SELECT 1+i, 'topic' || i, 'fixture', 0, 0, 0, '{{}}', 0, 0 FROM samples;
        INSERT INTO log (at, level, target, fields, wallet_id, trigger_id, market, transaction_id, chain, network, job_id)
            SELECT i%2048, CASE WHEN i%64 = 0 THEN 'error' ELSE 'info' END,
                   'event.' || (i%128), '{{}}', 'wallet' || (i%128), 'rule' || (i%128),
                   'market' || (i%128), 'tx' || (i%128), 'bitcoin', 'n' || (i%128), 1+(i%128) FROM samples;
        INSERT INTO "user" (id, email, name, scopes, session_secret, created_at)
            SELECT 'user' || i, 'u' || i || '@example.test', 'u', '[]', {byte}, 0 FROM samples;
        INSERT INTO user_key (id, user_id, name, secret_hash, secret, scopes, created_at)
            SELECT 'key' || i, 'user' || (i%16), 'key', {bytes}, 'fixture', '[]', 0 FROM samples;
        INSERT INTO network_endpoint (id, chain, network, url, position)
            SELECT 1000+i, 'bitcoin', 'n' || i, 'https://fixture.test', 0 FROM samples WHERE i < 128;
        INSERT INTO network_endpoint_failure (endpoint_id, at, kind, message)
            SELECT 1000 + (s.i%128), s.i + wave.i*4096, 'manual', 'fixture'
            FROM samples s CROSS JOIN samples wave WHERE wave.i < 4;
        ANALYZE "transaction"; ANALYZE leg; ANALYZE block;
        ANALYZE wallet; ANALYZE wallet_index; ANALYZE wallet_tag;
        ANALYZE "trigger"; ANALYZE trigger_run; ANALYZE log; ANALYZE q;
        ANALYZE "user"; ANALYZE user_key; ANALYZE network_endpoint_failure;
        "#
    )).await.unwrap();
}

#[tokio::test]
async fn list_plans_use_indexes_with_and_without_cursors() {
    crate::ledger_tests::with_db(async |db| {
        let conn = &mut *db.conn().await.unwrap();
        seed(conn).await;
        explain(conn, trigger_run::db::jobs_query(&[5, 12]))
            .await
            .page("q", &["id"], false, &[], false);
        let network = base::Network::new(base::Chain::new("bitcoin"), "n0");
        let key = (1, 64, 0, "tx2048".to_owned());
        let (position, order, broadcast) = dsql::choose!(
            [sqlite] => ("page_position", "page_order", "page_broadcast"),
            [pg] => ("position", "order", "broadcasted_at")
        );
        for after in [None, Some(key)] {
            let deep = after.is_some();
            explain(
                conn,
                transaction::db::page_query(&network, page(after.clone())),
            )
            .await
            .page(
                "transaction",
                &["chain", "network"],
                deep,
                &[position, order, broadcast, "txid"],
                true,
            );
            explain(
                conn,
                transaction::db::by_block_page_query("bitcoin.n0.00", page(after)),
            )
            .await
            .page("transaction", &["block"], deep, &[order, "txid"], true);
        }
        for after in [None, Some((i64::MAX, 0, 32, "tx2064".to_owned()))] {
            let deep = after.is_some();
            explain(
                conn,
                transaction::db::pending_page_query(&network, page(after)),
            )
            .await
            .page(
                "transaction",
                &["chain", "network"],
                deep,
                &[broadcast, "txid"],
                true,
            );
        }
        explain(
            conn,
            transaction::db::legs_query(vec!["bitcoin.n0.tx2048", "bitcoin.n0.tx2080"]),
        )
        .await
        .page("leg", &["transaction"], false, &[], false);
        for after in [None, Some((1, 64))] {
            explain(
                conn,
                leg::db::page_query("bitcoin.n0.a0.native", page(after)),
            )
            .await
            .page(
                "leg",
                &["wallet_index_id"],
                after.is_some(),
                &["position", "seq"],
                true,
            );
        }
        for cursor in [None, Some("2048")] {
            explain(
                conn,
                user::db::page_query(page(cursor.map(|n| format!("user{n}")))),
            )
            .await
            .page("user", &[], cursor.is_some(), &["id"], true);
            explain(
                conn,
                user_key::db::page_query("user0", page(cursor.map(|n| format!("key{n}")))),
            )
            .await
            .page("user_key", &["user_id"], cursor.is_some(), &["id"], true);
            explain(
                conn,
                trigger::db::page_query(page(cursor.map(|n| format!("rule{n}")))),
            )
            .await
            .page("trigger", &[], cursor.is_some(), &["id"], true);
        }
        for after in [None, Some("tag512".to_owned())] {
            let deep = after.is_some();
            explain(conn, wallet::db::tags_page_query(page(after)))
                .await
                .page("wallet_tag", &[], deep, &["tag"], true);
        }
        for after in [None, Some("bitcoin.n0.a2048".to_owned())] {
            // The outer result may legitimately sort the selected page after
            // attaching balances. Check the limited parent and child paths.
            let deep = after.is_some();
            let plan = explain(conn, wallet::db::page_query(page(after))).await;
            plan.page("parents", &[], deep, &["id"], false);
            plan.page("wi", &["wallet_id"], false, &[], false);
        }
        for after in [None, Some(2048)] {
            let deep = after.is_some();
            explain(conn, block::db::page_query(&network, page(after)))
                .await
                .page("block", &["chain", "network"], deep, &["position"], true);
            // Four waves: enough matching history beyond the cursor to
            // distinguish an ordered range plus LIMIT from sorting all hits.
            explain(
                conn,
                endpoint_failure::db::page_query(1000, page(after.map(|n| n * 4))),
            )
            .await
            .page(
                "network_endpoint_failure",
                &["endpoint_id"],
                deep,
                &["id"],
                true,
            );
            explain(conn, trigger_run::db::page_query("rule0", page(after)))
                .await
                .page("trigger_run", &["trigger"], deep, &["started_at"], true);
            for (columns, filter) in [
                (&[][..], LogFilter::default()),
                (
                    &["chain", "network"][..],
                    LogFilter {
                        network: Some(network.clone()),
                        ..Default::default()
                    },
                ),
                (
                    &["job_id"],
                    LogFilter {
                        job_id: Some(1),
                        ..Default::default()
                    },
                ),
                (
                    &["level"],
                    LogFilter {
                        level: Some(tracing::Level::ERROR),
                        only: true,
                        ..Default::default()
                    },
                ),
                (
                    &["wallet_id"],
                    LogFilter {
                        wallet_id: Some("wallet0".into()),
                        ..Default::default()
                    },
                ),
                (
                    &["transaction_id"],
                    LogFilter {
                        transaction_id: Some("tx0".into()),
                        ..Default::default()
                    },
                ),
                (
                    &["trigger_id"],
                    LogFilter {
                        trigger_id: Some("rule0".into()),
                        ..Default::default()
                    },
                ),
                (
                    &["market"],
                    LogFilter {
                        market: Some("market0".into()),
                        ..Default::default()
                    },
                ),
                (
                    &["target"],
                    LogFilter {
                        targets: vec!["event.0".into()],
                        ..Default::default()
                    },
                ),
            ] {
                explain(conn, log::db::page_query(&filter, page(after)))
                    .await
                    .page("log", columns, deep, &["id"], true);
            }
            // Either selective index (or an intersection) narrows this
            // combination. An id-only scan filtering both does not.
            let filter = LogFilter {
                wallet_id: Some("wallet0".into()),
                targets: vec!["event.0".into()],
                ..Default::default()
            };
            let plan = explain(conn, log::db::page_query(&filter, page(after))).await;
            assert!(
                plan.searches_on("log", &["wallet_id"]) || plan.searches_on("log", &["target"]),
                "{}",
                plan.detail
            );
            if deep {
                plan.page("log", &["id"], false, &[], false);
            }
        }
        // The time range and result order use different columns. A sort
        // of the handful of matching entries is not a history-wide sort.
        for (filter, cursor) in [
            (
                LogFilter {
                    before: Some(4),
                    ..Default::default()
                },
                2051,
            ),
            (
                LogFilter {
                    after: Some(2044),
                    ..Default::default()
                },
                2046,
            ),
        ] {
            for after in [None, Some(cursor)] {
                explain(conn, log::db::page_query(&filter, page(after)))
                    .await
                    .page("log", &["at"], false, &[], false);
            }
        }
        // Negative control in this test's disposable database. Even though
        // the PK still satisfies ORDER BY and the cursor, it cannot seek `at`.
        conn.batch_execute("DROP INDEX log_at").await.unwrap();
        let filter = LogFilter {
            before: Some(4),
            ..Default::default()
        };
        let plan = explain(conn, log::db::page_query(&filter, page(Some(2051)))).await;
        assert!(!plan.searches_on("log", &["at"]), "{}", plan.detail);
    })
    .await;
}
