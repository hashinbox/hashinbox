//! `log`: the events the server keeps, one row each, as its `tracing`
//! layer read them: written in batches (`usecase::logs::DbLayer`), pruned
//! by the prune job by level. A network's entry (a `network` field,
//! `chain/name`) names its network, a job's (a `job_id` field, the
//! executor's span) its job, a wallet's (a `wallet_id` field, or a
//! `wallet` address of its network) its wallet, a transaction's (a
//! `transaction_id` field, or a `txid` of its network) its transaction, a
//! trigger's (a `trigger_id` or `trigger` field) its trigger, a market's
//! (a `market` field, the market job's span) its market; any other names
//! none. An entry belongs to the organization its request or job runs in
//! (an `org` field, their span's); without one it is the server's own.

use std::collections::BTreeMap;

use base::{Address, Chain, Network};
use diesel::prelude::*;
use serde::Serialize;

use super::{
    Json,
    organization::{OrgId, Rows, rows_of},
    schema::log,
    transaction::TransactionId,
    wallet::WalletId,
};
use crate::events;

/// One kept event.
#[derive(
    Clone, Debug, PartialEq, Eq, Queryable, Selectable, Insertable, Serialize, utoipa::ToSchema,
)]
#[diesel(table_name = log, check_for_backend(dsql::Backend))]
#[schema(as = LogEntry)]
pub(crate) struct Log {
    /// Its id, newest highest: given as it is kept, so the same on the live
    /// stream (`/api/org/logs/stream`) as stored.
    pub(crate) id: i64,
    /// When it happened, Unix ms.
    pub(crate) at: i64,
    /// `error`, `warn`, `info`, `debug` or `trace`.
    pub(crate) level: String,
    /// The event's code: `rpc.http.failed`, `index.step`, … Its message is
    /// its template (`GET /api/logs/messages`) filled from `fields`.
    pub(crate) target: String,
    /// The event's own message, in place of its template; always present,
    /// null: none, the template's.
    #[schema(required)]
    pub(crate) message: Option<String>,
    /// Its fields and its spans' (`network`, `node`, …), as text.
    #[schema(value_type = BTreeMap<String, String>)]
    pub(crate) fields: Json<BTreeMap<String, String>>,
    /// Its network's chain; always present, null: no network's.
    #[schema(required)]
    pub(crate) chain: Option<String>,
    /// Its network's name; always present, null: no network's.
    #[schema(required)]
    pub(crate) network: Option<String>,
    /// The job it ran in; always present, null: none.
    #[schema(required)]
    pub(crate) job_id: Option<i64>,
    /// The wallet it concerns (`{chain}.{network}.{address}`); always
    /// present, null: none.
    #[schema(required)]
    pub(crate) wallet_id: Option<String>,
    /// The transaction it concerns (`{chain}.{network}.{txid}`); always
    /// present, null: none.
    #[schema(required)]
    pub(crate) transaction_id: Option<String>,
    /// The trigger it concerns; always present, null: none.
    #[schema(required)]
    pub(crate) trigger_id: Option<String>,
    /// The market it concerns (`binance`, …); always present, null: none.
    #[schema(required)]
    pub(crate) market: Option<String>,
    /// The organization its request or job ran in; none: the server's own.
    /// Shown by its `org` field alone.
    #[serde(skip)]
    pub(crate) org_id: Option<OrgId>,
}

/// Which entries a page reads: those `rows` takes, each filter unset
/// reading all of them. It has no default: a read names whose entries.
#[derive(Clone, Debug)]
pub(crate) struct LogFilter {
    /// Whose.
    pub(crate) rows: Rows,
    /// Of this network only.
    pub(crate) network: Option<base::Network>,
    /// Of this job only.
    pub(crate) job_id: Option<i64>,
    /// Of this wallet only.
    pub(crate) wallet_id: Option<String>,
    /// Of this transaction only.
    pub(crate) transaction_id: Option<String>,
    /// Of this trigger only.
    pub(crate) trigger_id: Option<String>,
    /// Of this market only.
    pub(crate) market: Option<String>,
    /// At this level or more severe; exactly it when `only`.
    pub(crate) level: Option<tracing::Level>,
    /// `level` alone, none more severe.
    pub(crate) only: bool,
    /// Of these targets (events) only; empty: of every one.
    pub(crate) targets: Vec<String>,
    /// From before this Unix ms only.
    pub(crate) before: Option<i64>,
    /// From this Unix ms on only; a page then reads oldest first.
    pub(crate) after: Option<i64>,
}

impl Log {
    /// Event `target` at `level`, read at `at` (Unix ms), with its own
    /// `message`, if any,
    /// and `fields` (its own and its spans'): its network from a `network`
    /// field (`chain/name`), its job from a `job_id` one, its wallet from a
    /// `wallet_id` one or a `wallet` address of its network, its
    /// transaction from a `transaction_id` one or a `txid` of its network,
    /// its trigger from a `trigger_id` or a `trigger` one, its market from
    /// a `market` one, its organization from an `org` one.
    pub(crate) fn new(
        at: i64,
        level: tracing::Level,
        target: String,
        message: Option<String>,
        mut fields: BTreeMap<String, String>,
    ) -> Self {
        if fields.get("org").is_some_and(String::is_empty) {
            fields.remove("org");
        }
        let named = fields
            .get("network")
            .and_then(|label| label.split_once('/'))
            .map(|(chain, name)| Network::new(Chain::new(chain), name));
        let job_id = fields.get("job_id").and_then(|id| id.parse().ok());
        let wallet = named.as_ref().zip(fields.get("wallet"));
        let wallet = wallet.and_then(|(network, wallet)| {
            WalletId::of(&Address::new(network.clone(), wallet)).ok()
        });
        let wallet_id = fields.get("wallet_id").cloned();
        let transaction = named.as_ref().zip(fields.get("txid"));
        let transaction =
            transaction.and_then(|(network, txid)| TransactionId::new(network, txid).ok());
        let transaction_id = fields.get("transaction_id").cloned();
        let trigger_id = fields.get("trigger_id").or_else(|| fields.get("trigger"));
        let trigger_id = trigger_id.cloned();
        let market = fields.get("market").cloned();
        let org_id = fields.get("org").and_then(|org| OrgId::parse(org).ok());
        Self {
            id: 0,
            at,
            level: level.as_str().to_ascii_lowercase(),
            target,
            message,
            chain: named.as_ref().map(|network| network.chain.to_string()),
            network: named.map(|network| network.name),
            fields: Json(fields),
            job_id,
            wallet_id: wallet_id.or_else(|| wallet.map(String::from)),
            transaction_id: transaction_id.or_else(|| transaction.map(String::from)),
            trigger_id,
            market,
            org_id,
        }
    }

    /// Without the server's own text of a failure (`error` of an
    /// `api.error`, its cause chain): the client was told its class alone.
    #[must_use]
    pub(crate) fn redacted(mut self) -> Self {
        if self.target == events::API_ERROR {
            self.fields.0.remove("error");
        }
        self
    }
}

/// Every level, most severe first.
const LEVELS: [tracing::Level; 5] = [
    tracing::Level::ERROR,
    tracing::Level::WARN,
    tracing::Level::INFO,
    tracing::Level::DEBUG,
    tracing::Level::TRACE,
];

impl LogFilter {
    /// Every entry `rows` takes.
    pub(crate) const fn of(rows: Rows) -> Self {
        Self {
            rows,
            network: None,
            job_id: None,
            wallet_id: None,
            transaction_id: None,
            trigger_id: None,
            market: None,
            level: None,
            only: false,
            targets: Vec::new(),
            before: None,
            after: None,
        }
    }

    /// Whether it reads `log`, as [`db::find_page`] would.
    pub(crate) fn matches(&self, log: &Log) -> bool {
        let network = self.network.as_ref().is_none_or(|network| {
            log.chain.as_deref() == Some(network.chain.to_string().as_str())
                && log.network.as_deref() == Some(network.name.as_str())
        });
        let level = log.level.parse::<tracing::Level>().ok();
        let level = level.is_some_and(|level| self.levels().contains(&level));
        self.rows.takes(log.org_id.as_ref())
            && network
            && level
            && self.job_id.is_none_or(|id| log.job_id == Some(id))
            && same(self.wallet_id.as_ref(), log.wallet_id.as_ref())
            && same(self.transaction_id.as_ref(), log.transaction_id.as_ref())
            && same(self.trigger_id.as_ref(), log.trigger_id.as_ref())
            && same(self.market.as_ref(), log.market.as_ref())
            && (self.targets.is_empty() || self.targets.contains(&log.target))
            && self.before.is_none_or(|before| log.at < before)
            && self.after.is_none_or(|after| log.at >= after)
    }

    /// The levels it reads, by name; every one when unset.
    fn level_names(&self) -> Vec<String> {
        let names = self.levels().into_iter();
        names
            .map(|level| level.as_str().to_ascii_lowercase())
            .collect()
    }

    /// The levels it reads: `level` and the more severe, or `level` alone
    /// (`only`); every one when unset.
    fn levels(&self) -> Vec<tracing::Level> {
        let Some(wanted) = self.level else {
            return LEVELS.to_vec();
        };
        let read = LEVELS.into_iter();
        read.filter(|level| (!self.only && *level <= wanted) || *level == wanted)
            .collect()
    }
}

/// Whether `held` is `wanted`, or nothing is wanted.
fn same(wanted: Option<&String>, held: Option<&String>) -> bool {
    wanted.is_none_or(|wanted| held == Some(wanted))
}

/// An entry's key is its id.
impl dsql::Keyed for Log {
    type Key = i64;

    fn key(&self) -> i64 {
        self.id
    }
}

/// The `log` table's statements.
pub(crate) mod db {
    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use diesel::sql_types::BigInt;
    use dsql::{Conn, InsertAll as _, Page, prelude::RunQueryDsl};

    /// Stores `logs`, each its own row, in one statement.
    ///
    /// # Errors
    ///
    /// When the write fails.
    pub(crate) async fn insert_all(conn: &mut Conn, logs: Vec<Log>) -> QueryResult<()> {
        log::table.insert_all(conn, logs).await.map(drop)
    }

    /// Every event (`target`) an entry `rows` takes is kept of, each once, in
    /// order.
    pub(crate) async fn find_targets(conn: &mut Conn, rows: &Rows) -> QueryResult<Vec<String>> {
        let targets = log::table
            .select(log::target)
            .distinct()
            .order(log::target.asc());
        rows_of!(targets, log::org_id, rows).load(conn).await
    }

    /// A page of the entries `filter` reads: newest first, after the
    /// cursor's id; with `filter.after`, oldest first, from its moment and
    /// past the cursor's id. An organization's are found by `log_org`;
    /// every one's and the server's by the primary key backwards.
    pub(crate) async fn find_page(
        conn: &mut Conn,
        filter: &LogFilter,
        page: Page<i64>,
    ) -> QueryResult<Vec<Log>> {
        let mut query = rows_of!(log::table, log::org_id, &filter.rows);
        if let Some(network) = &filter.network {
            query = query
                .filter(log::chain.eq(network.chain.to_string()))
                .filter(log::network.eq(network.name.clone()));
        }
        if let Some(job_id) = filter.job_id {
            query = query.filter(log::job_id.eq(job_id));
        }
        if let Some(wallet_id) = &filter.wallet_id {
            query = query.filter(log::wallet_id.eq(wallet_id.clone()));
        }
        if let Some(transaction_id) = &filter.transaction_id {
            query = query.filter(log::transaction_id.eq(transaction_id.clone()));
        }
        if let Some(trigger_id) = &filter.trigger_id {
            query = query.filter(log::trigger_id.eq(trigger_id.clone()));
        }
        if let Some(market) = &filter.market {
            query = query.filter(log::market.eq(market.clone()));
        }
        if filter.level.is_some() {
            query = query.filter(log::level.eq_any(filter.level_names()));
        }
        if !filter.targets.is_empty() {
            query = query.filter(log::target.eq_any(filter.targets.clone()));
        }
        if let Some(before) = filter.before {
            query = query.filter(log::at.lt(before));
        }
        let Some(after) = filter.after else {
            if let Some(cursor) = page.after {
                query = query.filter(log::id.lt(cursor));
            }
            return query
                .order(log::id.desc())
                .limit(page.limit)
                .select(Log::as_select())
                .load(conn)
                .await;
        };
        query = query.filter(log::at.ge(after));
        if let Some(cursor) = page.after {
            query = query.filter(log::id.gt(cursor));
        }
        query
            .order(log::id.asc())
            .limit(page.limit)
            .select(Log::as_select())
            .load(conn)
            .await
    }

    /// Deletes the `debug` and `trace` entries from before `routine_before`
    /// (Unix ms), and every entry from before `before`; how many.
    pub(crate) async fn delete_before(
        conn: &mut Conn,
        routine_before: i64,
        before: i64,
    ) -> QueryResult<usize> {
        let routine = log::level
            .eq_any(["debug", "trace"])
            .and(log::at.lt(routine_before));
        diesel::delete(log::table.filter(routine.or(log::at.lt(before))))
            .execute(conn)
            .await
    }

    /// Deletes each `(job_id, org_id)` group's entries beyond its newest
    /// `keep`; how many. Partitioning by `org_id` as well as `job_id` ensures
    /// server-level or noisy-tenant logs on the shared `index` job never
    /// evict another organization's `index.leg`/`index.found`/`index.settle.*`
    /// history.
    pub(crate) async fn delete_beyond_per_job(conn: &mut Conn, keep: i64) -> QueryResult<usize> {
        diesel::sql_query(
            "DELETE FROM log WHERE id IN (
                SELECT id FROM (
                    SELECT id, ROW_NUMBER() OVER (
                        PARTITION BY job_id, org_id ORDER BY id DESC
                    ) AS place
                    FROM log WHERE job_id IS NOT NULL
                ) l
                WHERE place > $1
            )",
        )
        .bind::<BigInt, _>(keep)
        .execute(conn)
        .await
    }

    /// Deletes the entries of no job but the newest `keep` of each network of
    /// each organization, of each organization outside a network, and of the
    /// server's own; how many. One organization's never count against
    /// another's, nor a network's against what its users did.
    pub(crate) async fn delete_jobless_beyond_per_network(
        conn: &mut Conn,
        keep: i64,
    ) -> QueryResult<usize> {
        diesel::sql_query(
            "DELETE FROM log WHERE id IN (
                SELECT id FROM (
                    SELECT id, ROW_NUMBER() OVER (
                        PARTITION BY org_id, chain, network ORDER BY id DESC
                    ) AS place
                    FROM log WHERE job_id IS NULL
                ) l
                WHERE place > $1
            )",
        )
        .bind::<BigInt, _>(keep)
        .execute(conn)
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Log, LogFilter, OrgId, Rows};

    /// An entry of event `target`; with `org`, one whose event or span
    /// names that organization.
    fn entry(target: &str, org: Option<&str>) -> Log {
        let named = org.map(|org| ("org".to_owned(), org.to_owned()));
        let error = Some(("error".to_owned(), "the cause".to_owned()));
        let fields: BTreeMap<String, String> = named.into_iter().chain(error).collect();
        Log::new(1, tracing::Level::INFO, target.to_owned(), None, fields)
    }

    #[test]
    fn an_entry_is_the_organizations_its_span_names() {
        let acme = OrgId::parse("acme").unwrap();
        for target in ["api.error", "rpc.http.failed", "job.run", "hyper_util"] {
            assert_eq!(entry(target, Some("acme")).org_id, Some(acme.clone()));
            assert_eq!(entry(target, None).org_id, None, "{target}: the server's");
            assert_eq!(entry(target, Some("Not A Slug")).org_id, None, "{target}");
        }
    }

    #[test]
    fn only_a_failed_requests_cause_is_redacted() {
        let kept = |target| {
            entry(target, None)
                .redacted()
                .fields
                .0
                .contains_key("error")
        };
        assert!(!kept("api.error"));
        assert!(kept("rpc.http.failed"));
    }

    #[test]
    fn a_filter_reads_an_entry_of_the_rows_it_takes() {
        let acme = OrgId::parse("acme").unwrap();
        let entries = [
            entry("job.run", Some("acme")),
            entry("job.run", Some("other")),
            entry("app.start", None),
        ];
        for (rows, taken) in [
            (Rows::Of(acme), [true, false, false]),
            (Rows::Server, [false, false, true]),
            (Rows::All, [true, true, true]),
        ] {
            let filter = LogFilter::of(rows);
            let read = entries.each_ref().map(|log| filter.matches(log));
            assert_eq!(read, taken, "{filter:?}");
        }
    }
}
