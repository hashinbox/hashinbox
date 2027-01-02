//! Every network's RPC nodes, one `network_endpoint` row each, in failover
//! order (seeded by `init.*.sql`), changed by verified edits. A node with its
//! counts and state is read with its network (`network`).

use super::{EndpointFailure, EndpointStats, organization::OrgId, schema::network_endpoint};
use base::Network;
use diesel::{prelude::*, upsert::excluded};
use error::{Context as _, Kind, ResultExt as _, Wrap as _, ensure};

use serde::Serialize;

/// One stored node of a network, with its counts and state.
#[derive(Clone, Debug, Serialize, utoipa::ToSchema)]
#[schema(as = RpcNode)]
pub(crate) struct Endpoint {
    /// Its id: what a route and removal name.
    pub(crate) id: i64,
    /// Its URL as stored.
    #[schema(value_type = String)]
    pub(crate) url: rpc::Endpoint,
    /// Its failover position, lowest first.
    pub(crate) position: i64,
    /// Its calls.
    pub(crate) stats: EndpointStats,
    /// Its newest record while that is not an enable: what disabled it, its
    /// `message` why. Always present, null: enabled, the transport uses it.
    #[schema(required)]
    pub(crate) disabled: Option<EndpointFailure>,
}

collection! {
    /// A network's nodes, in failover order.
    #[derive(Clone, Debug, Default, Serialize)]
    Endpoints(Endpoint)
}

impl Endpoints {
    /// How many are enabled; 0: no call can go out.
    pub(crate) fn enabled(&self) -> usize {
        self.iter().filter(|node| node.disabled.is_none()).count()
    }

    /// Their ids, in order.
    pub(crate) fn ids(&self) -> Vec<i64> {
        self.iter().map(|node| node.id).collect()
    }

    /// Their URLs, in order.
    pub(crate) fn urls(&self) -> Vec<rpc::Endpoint> {
        self.iter().map(|node| node.url.clone()).collect()
    }
}

/// The most endpoints one network may list.
const MOST: usize = 16;

/// A network's node URLs in failover order: one to [`MOST`], each once.
#[derive(Clone, Debug)]
pub(crate) struct RpcEndpoints(Vec<rpc::Endpoint>);

impl RpcEndpoints {
    /// `endpoints`, in order, unchecked ([`Self::validate`]).
    pub(crate) const fn new(endpoints: Vec<rpc::Endpoint>) -> Self {
        Self(endpoints)
    }

    /// Checks every endpoint, in order; asks no node.
    ///
    /// # Errors
    ///
    /// Invalid argument, field `nodes`, naming the position of the first
    /// unusable or repeated endpoint, or the list's size when it is empty or
    /// longer than [`MOST`].
    pub(crate) fn validate(&self) -> error::Result<()> {
        let endpoints = &self.0;
        ensure!(
            (1..=MOST).contains(&endpoints.len()),
            InvalidArgument,
            field = "nodes",
            "a network lists between 1 and {MOST} RPC nodes"
        );
        for (position, endpoint) in endpoints.iter().enumerate() {
            endpoint
                .validate()
                .with_kind(Kind::InvalidArgument)
                .context(format_args!("RPC node {position}"))
                .field("nodes", format!("RPC node {position} is not usable"))?;
            ensure!(
                !endpoints[..position].iter().any(|e| e.url == endpoint.url),
                InvalidArgument,
                field = "nodes",
                "RPC node {position} is listed twice"
            );
        }
        Ok(())
    }

    /// The endpoints, in failover order.
    pub(crate) fn nodes(&self) -> &[rpc::Endpoint] {
        &self.0
    }
}

/// The `network_endpoint` table's statements.
pub(crate) mod db {
    use std::collections::BTreeMap;

    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use base::Chain;
    use diesel::sql_types::{BigInt, Nullable, Text};
    use dsql::{Conn, prelude::RunQueryDsl};

    /// One stored endpoint row with its counts and latest disabling failure.
    #[derive(QueryableByName)]
    struct Row {
        #[diesel(sql_type = Text)]
        chain: String,
        #[diesel(sql_type = Text)]
        network: String,
        #[diesel(sql_type = BigInt)]
        id: i64,
        #[diesel(sql_type = Text)]
        url: String,
        #[diesel(sql_type = BigInt)]
        position: i64,
        #[diesel(sql_type = BigInt)]
        calls: i64,
        #[diesel(sql_type = BigInt)]
        failed_calls: i64,
        #[diesel(sql_type = BigInt)]
        updated_at: i64,
        #[diesel(sql_type = Nullable<BigInt>)]
        failure_id: Option<i64>,
        #[diesel(sql_type = Nullable<BigInt>)]
        failure_at: Option<i64>,
        #[diesel(sql_type = Nullable<Text>)]
        failure_kind: Option<String>,
        #[diesel(sql_type = Nullable<Text>)]
        failure_message: Option<String>,
    }

    impl From<Row> for Endpoint {
        fn from(row: Row) -> Self {
            let disabled = match (
                row.failure_id,
                row.failure_at,
                row.failure_kind,
                row.failure_message,
            ) {
                (Some(id), Some(at), Some(kind), Some(message)) if kind != "enabled" => {
                    Some(EndpointFailure {
                        id,
                        endpoint_id: row.id,
                        at,
                        kind,
                        message,
                    })
                }
                _ => None,
            };
            Self {
                id: row.id,
                url: rpc::Endpoint::new(row.url),
                position: row.position,
                stats: EndpointStats {
                    endpoint_id: row.id,
                    calls: row.calls,
                    failed_calls: row.failed_calls,
                    updated_at: row.updated_at,
                },
                disabled,
            }
        }
    }

    /// Shared `SELECT ... FROM network_endpoint` with stats and newest failure
    /// resolved via `LEFT JOIN LATERAL` on `network_endpoint_failure_endpoint`.
    const SELECT_WITH_STATE: &str = "SELECT
            e.chain,
            e.network,
            e.id,
            e.url,
            e.position,
            s.calls,
            s.failed_calls,
            s.updated_at,
            f.id AS failure_id,
            f.at AS failure_at,
            f.kind AS failure_kind,
            f.message AS failure_message
        FROM network_endpoint e
        JOIN network_endpoint_stats s ON s.endpoint_id = e.id
        LEFT JOIN LATERAL (
            SELECT id, at, kind, message
            FROM network_endpoint_failure
            WHERE endpoint_id = e.id
            ORDER BY id DESC
            LIMIT 1
        ) f ON TRUE";

    /// The stored nodes of `owner` (`None`: server nodes, `Some`: `org`'s
    /// custom nodes) on `network`, in failover order. Branches on `org_id`
    /// nullability so Postgres uses the partial indexes
    /// `network_endpoint_owner` / `network_endpoint_server`.
    pub(crate) async fn find_of(
        conn: &mut Conn,
        owner: Option<&OrgId>,
        network: &Network,
    ) -> QueryResult<Endpoints> {
        let rows: Vec<Row> = match owner {
            Some(org) => {
                diesel::sql_query(format!(
                    "{SELECT_WITH_STATE}
                    WHERE e.org_id = $1
                      AND e.chain = $2
                      AND e.network = $3
                    ORDER BY e.position, e.id"
                ))
                .bind::<Text, _>(org.as_str())
                .bind::<Text, _>(network.chain.as_str())
                .bind::<Text, _>(&network.name)
                .load(conn)
                .await?
            }
            None => {
                diesel::sql_query(format!(
                    "{SELECT_WITH_STATE}
                    WHERE e.org_id IS NULL
                      AND e.chain = $1
                      AND e.network = $2
                    ORDER BY e.position, e.id"
                ))
                .bind::<Text, _>(network.chain.as_str())
                .bind::<Text, _>(&network.name)
                .load(conn)
                .await?
            }
        };
        Ok(rows.into_iter().map(Endpoint::from).collect())
    }

    /// Every custom node of `org`, grouped by network, in failover order.
    pub(crate) async fn find_all_of_org(
        conn: &mut Conn,
        org: &OrgId,
    ) -> QueryResult<BTreeMap<Network, Endpoints>> {
        let rows: Vec<Row> = diesel::sql_query(format!(
            "{SELECT_WITH_STATE}
            WHERE e.org_id = $1
            ORDER BY e.chain, e.network, e.position, e.id"
        ))
        .bind::<Text, _>(org.as_str())
        .load(conn)
        .await?;
        let mut by_network: BTreeMap<Network, Vec<Endpoint>> = BTreeMap::new();
        for row in rows {
            let key = Network::new(Chain::new(&row.chain), &row.network);
            by_network.entry(key).or_default().push(Endpoint::from(row));
        }
        Ok(by_network
            .into_iter()
            .map(|(network, list)| (network, Endpoints::from(list)))
            .collect())
    }

    /// Makes `endpoints` the stored ones of `owner` (`None`: server,
    /// `Some`: organization) on `network`, in their order: a URL already
    /// stored keeps its id (and routes), one no longer listed is deleted with
    /// its routes. Upserts, one statement each, in the caller's transaction.
    ///
    /// # Errors
    ///
    /// When a write fails.
    pub(crate) async fn upsert(
        conn: &mut Conn,
        owner: Option<&OrgId>,
        network: &Network,
        endpoints: &RpcEndpoints,
    ) -> error::Result<()> {
        let urls: Vec<&str> = endpoints.0.iter().map(|e| e.url.as_str()).collect();
        let mut gone = diesel::delete(network_endpoint::table)
            .filter(network_endpoint::chain.eq(network.chain.as_str()))
            .filter(network_endpoint::network.eq(&network.name))
            .filter(network_endpoint::url.ne_all(&urls))
            .into_boxed();
        gone = match owner {
            Some(org) => gone.filter(network_endpoint::org_id.eq(org)),
            None => gone.filter(network_endpoint::org_id.is_null()),
        };
        gone.execute(conn).await?;
        for (position, url) in urls.iter().enumerate() {
            diesel::insert_into(network_endpoint::table)
                .values((
                    network_endpoint::org_id.eq(owner),
                    network_endpoint::chain.eq(network.chain.as_str()),
                    network_endpoint::network.eq(&network.name),
                    network_endpoint::url.eq(url),
                    network_endpoint::position
                        .eq(i64::try_from(position).wrap(error::Kind::Internal)?),
                ))
                .on_conflict((
                    network_endpoint::org_id,
                    network_endpoint::chain,
                    network_endpoint::network,
                    network_endpoint::url,
                ))
                .do_update()
                .set(network_endpoint::position.eq(excluded(network_endpoint::position)))
                .execute(conn)
                .await?;
        }
        Ok(())
    }

    /// Removes every node of `owner` on `network` (with its routes, stats
    /// and failures by cascade). How many.
    pub(crate) async fn delete_all(
        conn: &mut Conn,
        owner: Option<&OrgId>,
        network: &Network,
    ) -> QueryResult<usize> {
        let mut query = diesel::delete(network_endpoint::table)
            .filter(network_endpoint::chain.eq(network.chain.as_str()))
            .filter(network_endpoint::network.eq(&network.name))
            .into_boxed();
        query = match owner {
            Some(org) => query.filter(network_endpoint::org_id.eq(org)),
            None => query.filter(network_endpoint::org_id.is_null()),
        };
        query.execute(conn).await
    }
}
