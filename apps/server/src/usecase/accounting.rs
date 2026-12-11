//! One writer per chain/network. Holds no lock across signing or node calls.

#[cfg(test)]
mod tests;

/// Stable FNV-1a 64 over a namespace and length-prefixed UTF-8 components.
/// A collision only serializes two unrelated networks.
fn key(network: &base::Network) -> i64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for part in [
        "hashinbox:accounting:v1",
        network.chain.as_str(),
        &network.name,
    ] {
        for byte in (part.len() as u64)
            .to_be_bytes()
            .iter()
            .chain(part.as_bytes())
        {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x100_0000_01b3);
        }
    }
    i64::from_be_bytes(hash.to_be_bytes())
}

/// Proof that a network's write transaction is active; only `write` can
/// construct this. Inner payment helpers cannot run on an unlocked connection.
pub(crate) struct Write<'a> {
    conn: &'a mut dsql::Conn,
    network: &'a base::Network,
}

impl Write<'_> {
    pub(crate) fn require(&self, network: &base::Network) -> error::Result<()> {
        error::ensure!(
            self.network == network,
            FailedPrecondition,
            "wrong network for accounting write"
        );
        Ok(())
    }
}

impl std::ops::Deref for Write<'_> {
    type Target = dsql::Conn;
    fn deref(&self) -> &Self::Target {
        self.conn
    }
}
impl std::ops::DerefMut for Write<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn
    }
}

/// Serialize accounting decisions and mutations in a single write transaction.
pub(crate) async fn write<T>(
    conn: &mut dsql::Conn,
    network: &base::Network,
    work: impl AsyncFnOnce(&mut Write<'_>) -> error::Result<T>,
) -> error::Result<T> {
    dsql::locked(conn, key(network), async |conn| {
        work(&mut Write { conn, network }).await
    })
    .await
}
