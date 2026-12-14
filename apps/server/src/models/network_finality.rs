//! The last finalized block observed on each network, independent of index progress.

/// Statements on `network_finality`.
pub(crate) mod db {
    use base::{BlockHash, FinalizedBlock, Network};
    use diesel::prelude::*;
    use dsql::{Conn, prelude::RunQueryDsl};

    use crate::models::{
        int,
        schema::network_finality::{chain, hash, network, position, table},
        uint,
    };

    /// Read errors must never look like a network with no report yet.
    pub(crate) async fn get(
        conn: &mut Conn,
        key: &Network,
    ) -> error::Result<Option<FinalizedBlock>> {
        let row = table
            .find((key.chain.as_str(), &key.name))
            .select((position, hash))
            .first::<(i64, Vec<u8>)>(conn)
            .await
            .optional()?;
        row.map(|(height, bytes)| {
            Ok(FinalizedBlock {
                position: uint(height)?,
                hash: BlockHash(bytes),
            })
        })
        .transpose()
    }

    /// Compare and swap: a concurrent observer may have advanced while the
    /// node was answering. Retry against its block instead of overwriting it.
    pub(crate) async fn advance(
        conn: &mut Conn,
        key: &Network,
        previous: Option<&FinalizedBlock>,
        next: &FinalizedBlock,
    ) -> error::Result<()> {
        let id = (key.chain.as_str(), &key.name);
        let height = int(next.position)?;
        let bytes = &next.hash.0;
        let changed = if let Some(old) = previous {
            diesel::update(
                table
                    .find(id)
                    .filter(position.eq(int(old.position)?))
                    .filter(hash.eq(&old.hash.0)),
            )
            .set((position.eq(height), hash.eq(bytes)))
            .execute(conn)
            .await?
        } else {
            diesel::insert_into(table)
                .values((
                    chain.eq(id.0),
                    network.eq(id.1),
                    position.eq(height),
                    hash.eq(bytes),
                ))
                .on_conflict_do_nothing()
                .execute(conn)
                .await?
        };
        // Two simultaneous readers of the same block can both proceed.
        if changed == 0 {
            let saved = get(conn, key).await?;
            error::ensure!(
                saved.as_ref() == Some(next),
                Aborted,
                "finalized block changed, retry"
            );
        }
        Ok(())
    }
}
