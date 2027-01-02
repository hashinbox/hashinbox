//! Every network's routed methods, `network_endpoint_route` rows: a method
//! spread round robin over some of the network's endpoints; every other
//! method goes to all of them, highest tip first (`usecase::Transport`).

use std::collections::BTreeSet;

use error::{bail, ensure};

use super::{Endpoints, schema::network_endpoint_route};
use diesel::prelude::*;
use serde::{Deserialize, Serialize};

/// One method and the endpoints taking turns serving it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, utoipa::ToSchema)]
#[schema(as = RpcRoute)]
#[serde(deny_unknown_fields)]
pub(crate) struct Route {
    /// The JSON-RPC method, exactly as sent, e.g. `getBlock`.
    pub(crate) method: String,
    /// The network's endpoints taking turns, by id.
    pub(crate) endpoint_ids: Vec<i64>,
}

impl Route {
    /// Checks it, reading nothing: a non-empty method, over one or more
    /// nodes, each named once.
    ///
    /// # Errors
    ///
    /// Invalid argument, field `routes`, saying what does not check.
    pub(crate) fn validate(&self) -> error::Result<()> {
        let method = &self.method;
        ensure!(
            !method.trim().is_empty(),
            InvalidArgument,
            field = "routes",
            "a route's method is empty"
        );
        ensure!(
            !self.endpoint_ids.is_empty(),
            InvalidArgument,
            field = "routes",
            "{method} is routed to no node"
        );
        let ids: BTreeSet<_> = self.endpoint_ids.iter().collect();
        ensure!(
            ids.len() == self.endpoint_ids.len(),
            InvalidArgument,
            field = "routes",
            "{method} names a node twice"
        );
        Ok(())
    }
}

/// A network's routes: each valid, each method routed once ([`Routes::validate`]).
#[derive(Clone, Debug)]
pub(crate) struct Routes(Vec<Route>);

impl Routes {
    /// `routes`, unchecked ([`Self::validate`]).
    pub(crate) const fn new(routes: Vec<Route>) -> Self {
        Self(routes)
    }

    /// Checks each route ([`Route::validate`]) and that each method is
    /// routed once.
    ///
    /// # Errors
    ///
    /// Invalid argument, field `routes`, naming the first route that does
    /// not check.
    pub(crate) fn validate(&self) -> error::Result<()> {
        let mut methods = BTreeSet::new();
        for route in &self.0 {
            route.validate()?;
            let method = &route.method;
            ensure!(
                methods.insert(method),
                InvalidArgument,
                field = "routes",
                "{method} is routed twice"
            );
        }
        Ok(())
    }

    /// Checks that every node it names is one of `endpoints`.
    ///
    /// # Errors
    ///
    /// Invalid argument, field `routes`, naming the first route over a node
    /// of no `endpoints`.
    pub(crate) fn within(&self, endpoints: &Endpoints) -> error::Result<()> {
        for route in &self.0 {
            let foreign = route
                .endpoint_ids
                .iter()
                .filter(|id| !endpoints.iter().any(|e| e.id == **id));
            if let Some(id) = foreign.min() {
                bail!(
                    InvalidArgument,
                    field = "routes",
                    "{}: no node {id} in this network",
                    route.method
                );
            }
        }
        Ok(())
    }
}

/// The `network_endpoint_route` table's statements.
pub(crate) mod db {
    use std::collections::BTreeMap;

    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use base::{Chain, Network};
    use dsql::{Conn, InsertAll as _, prelude::RunQueryDsl};

    use crate::models::{organization::OrgId, schema::network_endpoint};

    /// The stored routes of `owner` (`None`: server, `Some`: organization)
    /// on `network`, by method, each with its endpoints in failover order.
    pub(crate) async fn find_of(
        conn: &mut Conn,
        owner: Option<&OrgId>,
        network: &Network,
    ) -> QueryResult<Vec<Route>> {
        let mut query = network_endpoint_route::table
            .inner_join(network_endpoint::table)
            .filter(network_endpoint::chain.eq(network.chain.as_str()))
            .filter(network_endpoint::network.eq(&network.name))
            .order((
                network_endpoint_route::method,
                network_endpoint::position,
                network_endpoint::id,
            ))
            .select((network_endpoint_route::method, network_endpoint::id))
            .into_boxed();
        query = match owner {
            Some(org) => query.filter(network_endpoint::org_id.eq(org)),
            None => query.filter(network_endpoint::org_id.is_null()),
        };
        let rows: Vec<(String, i64)> = query.load(conn).await?;
        Ok(grouped(rows))
    }

    /// Every custom route of `org`, grouped by network, by method.
    pub(crate) async fn find_all_of_org(
        conn: &mut Conn,
        org: &OrgId,
    ) -> QueryResult<BTreeMap<Network, Vec<Route>>> {
        let rows: Vec<(String, String, String, i64)> = network_endpoint_route::table
            .inner_join(network_endpoint::table)
            .filter(network_endpoint::org_id.eq(org))
            .order((
                network_endpoint::chain,
                network_endpoint::network,
                network_endpoint_route::method,
                network_endpoint::position,
                network_endpoint::id,
            ))
            .select((
                network_endpoint::chain,
                network_endpoint::network,
                network_endpoint_route::method,
                network_endpoint::id,
            ))
            .load(conn)
            .await?;
        let mut by_network: BTreeMap<Network, Vec<(String, i64)>> = BTreeMap::new();
        for (chain, network, method, id) in rows {
            let key = Network::new(Chain::new(&chain), &network);
            by_network.entry(key).or_default().push((method, id));
        }
        Ok(by_network
            .into_iter()
            .map(|(network, rows)| (network, grouped(rows)))
            .collect())
    }

    /// `(method, endpoint_id)` rows sorted by method into [`Route`]s.
    fn grouped(rows: Vec<(String, i64)>) -> Vec<Route> {
        let mut routes: Vec<Route> = Vec::new();
        for (method, endpoint_id) in rows {
            if let Some(last) = routes.last_mut().filter(|last| last.method == method) {
                last.endpoint_ids.push(endpoint_id);
            } else {
                routes.push(Route {
                    method,
                    endpoint_ids: vec![endpoint_id],
                });
            }
        }
        routes
    }

    /// Makes `routes` the stored ones of the network whose nodes are
    /// `endpoint_ids`.
    ///
    /// # Errors
    ///
    /// When a write fails.
    pub(crate) async fn update(
        conn: &mut Conn,
        endpoint_ids: &[i64],
        routes: &Routes,
    ) -> error::Result<()> {
        for route in &routes.0 {
            for id in &route.endpoint_ids {
                ensure!(
                    endpoint_ids.contains(id),
                    InvalidArgument,
                    "route `{}` references endpoint {id}, which does not belong to this scope",
                    route.method
                );
            }
        }
        diesel::delete(network_endpoint_route::table)
            .filter(network_endpoint_route::endpoint_id.eq_any(endpoint_ids))
            .execute(conn)
            .await?;
        let rows: Vec<_> = routes
            .0
            .iter()
            .flat_map(|route| {
                route.endpoint_ids.iter().map(|id| {
                    (
                        network_endpoint_route::endpoint_id.eq(*id),
                        network_endpoint_route::method.eq(route.method.clone()),
                    )
                })
            })
            .collect();
        network_endpoint_route::table.insert_all(conn, rows).await?;
        Ok(())
    }
}
