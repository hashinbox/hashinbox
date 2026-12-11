//! Every RPC node's counts, one `network_endpoint_stats` row each, made with
//! its node, added to as each request finishes
//! (`usecase::decorators::Counter`).

use serde::Serialize;

/// One node's counts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, utoipa::ToSchema)]
#[schema(as = RpcNodeStats)]
pub(crate) struct EndpointStats {
    /// The node's id.
    pub(crate) endpoint_id: i64,
    /// HTTP requests that reached it and finished.
    pub(crate) calls: i64,
    /// Of those, the ones that failed.
    pub(crate) failed_calls: i64,
    /// Unix ms of the last; when the node was stored if none.
    pub(crate) updated_at: i64,
}

/// The `network_endpoint_stats` table's statements.
pub(crate) mod db {
    use diesel::prelude::*;
    use dsql::{Conn, prelude::RunQueryDsl};

    use crate::models::schema::network_endpoint_stats::dsl::{
        calls, failed_calls, network_endpoint_stats, updated_at,
    };

    /// Seeds every endpoint's counters at installation time, in the migration transaction.
    pub(crate) async fn seed(conn: &mut Conn, at: i64) -> QueryResult<usize> {
        use crate::models::schema::{network_endpoint, network_endpoint_stats::endpoint_id};
        use diesel::{IntoSql as _, sql_types::BigInt};

        network_endpoint::table
            .select((
                network_endpoint::id,
                0_i64.into_sql::<BigInt>(),
                0_i64.into_sql::<BigInt>(),
                at.into_sql::<BigInt>(),
            ))
            .insert_into(network_endpoint_stats)
            .into_columns((endpoint_id, calls, failed_calls, updated_at))
            .execute(conn)
            .await
    }

    /// Initializes a new node in the caller's write. Existing nodes keep their counters.
    pub(crate) async fn ensure(conn: &mut Conn, id: i64, at: i64) -> QueryResult<usize> {
        use crate::models::schema::network_endpoint_stats::endpoint_id;
        diesel::insert_into(network_endpoint_stats)
            .values((
                endpoint_id.eq(id),
                calls.eq(0),
                failed_calls.eq(0),
                updated_at.eq(at),
            ))
            .on_conflict(endpoint_id)
            .do_nothing()
            .execute(conn)
            .await
    }

    /// Counts one call of node `endpoint_id` at `at` (Unix ms), `failed` or
    /// not. A node no longer stored has no row: nothing.
    ///
    /// # Errors
    ///
    /// The write.
    pub(crate) async fn add_call(
        conn: &mut Conn,
        endpoint_id: i64,
        failed: bool,
        at: i64,
    ) -> QueryResult<usize> {
        diesel::update(network_endpoint_stats.find(endpoint_id))
            .set((
                calls.eq(calls + 1),
                failed_calls.eq(failed_calls + i64::from(failed)),
                updated_at.eq(at),
            ))
            .execute(conn)
            .await
    }
}
