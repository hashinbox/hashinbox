//! `transaction`: kept transactions, once per txid, pending (no block) or
//! mined in a kept block.

use error::Wrap as _;
use std::collections::{BTreeMap, BTreeSet};

use base::{Chain, Decimal, Network, Networked, Reason, TransactionState};
use diesel::{
    deserialize::FromSqlRow,
    expression::AsExpression,
    prelude::*,
    sql_types::{BigInt, Text},
};
use error::{Context as _, ensure};

use super::{
    Id, IdError, Leg,
    block::BlockId,
    id::typed_id,
    int, leg,
    schema::{self, transactions},
    uint, wallet_index,
};

/// A transaction's id: `{chain}.{network}.{txid}`.
#[derive(Clone, Debug, PartialEq, Eq, AsExpression, FromSqlRow)]
#[diesel(sql_type = Text)]
pub(crate) struct TransactionId {
    pub(crate) network: Network,
    pub(crate) txid: String,
    id: Id,
}

impl TransactionId {
    /// The id of `txid` of `network`.
    ///
    /// # Errors
    ///
    /// When a part holds a dot.
    pub(crate) fn new(network: &Network, txid: &str) -> Result<Self, IdError> {
        let id = Id::new(&[network.chain.as_str(), &network.name, txid])?;
        Ok(Self {
            network: network.clone(),
            txid: txid.to_owned(),
            id,
        })
    }

    /// `text` as a transaction id.
    ///
    /// # Errors
    ///
    /// Unless it has its three parts.
    pub(crate) fn parse(text: &str) -> Result<Self, IdError> {
        let [chain, network, txid] = Id::parts::<3>(text, "{chain}.{network}.{txid}")?;
        Self::new(&Network::new(Chain::new(chain), network), txid)
    }
}

typed_id!(TransactionId, network);

/// The `state` and `reason` columns of `state`.
///
/// # Errors
///
/// When a revert reason does not encode.
pub(crate) fn encode_state(state: &TransactionState) -> error::Result<(i32, Option<String>)> {
    Ok(match state {
        TransactionState::Pending => (0, None),
        TransactionState::Succeeded => (1, None),
        TransactionState::Reverted(reason) => (
            2,
            reason
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .wrap(error::Kind::Internal)
                .context("a revert reason did not encode")?,
        ),
    })
}

/// The state stored as `state` and `reason`.
///
/// # Errors
///
/// When a stored revert reason does not decode.
pub(crate) fn decode_state(state: i32, reason: Option<&str>) -> error::Result<TransactionState> {
    Ok(match state {
        0 => TransactionState::Pending,
        1 => TransactionState::Succeeded,
        _ => TransactionState::Reverted(
            reason
                .map(serde_json::from_str::<Reason>)
                .transpose()
                .wrap(error::Kind::Internal)
                .context("a stored revert reason does not decode")?,
        ),
    })
}

/// A stored revert reason as the API shows it: a JSON string decoded
/// (`"reverted"`, not `"\"reverted\""`), anything else as stored.
fn shown_reason<S: serde::Serializer>(
    reason: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let shown = reason
        .as_deref()
        .map(|stored| serde_json::from_str::<String>(stored).unwrap_or_else(|_| stored.to_owned()));
    serde::Serialize::serialize(&shown, serializer)
}

/// A kept transaction with its watched legs in transaction order.
#[derive(Clone, Debug, Insertable, AsChangeset, serde::Serialize, utoipa::ToSchema)]
#[diesel(table_name = transactions, treat_none_as_null = true)]
pub(crate) struct Transaction {
    /// `{chain}.{network}.{txid}`.
    #[schema(value_type = String)]
    pub(crate) id: TransactionId,
    /// Its block; null while pending.
    #[schema(value_type = Option<String>)]
    pub(crate) block: Option<BlockId>,
    pub(crate) chain: String,
    pub(crate) network: String,
    /// Chain-native transaction id.
    pub(crate) txid: String,
    /// Its position in its block; null while pending.
    pub(crate) order: Option<i64>,
    /// 0 pending, 1 succeeded, 2 reverted.
    pub(crate) state: i32,
    /// Why it reverted, when the chain said (`reverted`); null otherwise.
    /// Stored as JSON, shown decoded.
    #[serde(serialize_with = "shown_reason")]
    pub(crate) reason: Option<String>,
    /// The signed transaction in its chain's encoding.
    #[serde(skip)]
    pub(crate) bytes: Vec<u8>,
    /// Unix ms this server recorded it, before its first broadcast: set
    /// exactly on this server's sends, mined or not; null on every other.
    /// Mining keeps it.
    #[diesel(skip_update)]
    pub(crate) broadcasted_at: Option<i64>,
    /// Its block's position; null while pending.
    pub(crate) position: Option<i64>,
    /// Its kept legs, in order.
    #[diesel(skip_insertion, skip_update)]
    pub(crate) legs: Vec<Leg>,
}

/// A page key: (block position, `i64::MAX` while pending; `order`;
/// `broadcasted_at`; `txid`), nulls as `0`, written
/// `"{position}:{order}:{broadcasted_at}:{txid}"`.
pub(crate) type Key = (i64, i64, i64, String);

/// One key every list reads the parts it sorts by from.
impl dsql::Keyed for Transaction {
    type Key = Key;

    fn key(&self) -> Key {
        (
            self.position.unwrap_or(i64::MAX),
            self.order.unwrap_or(0),
            self.broadcasted_at.unwrap_or(0),
            self.txid.clone(),
        )
    }
}

impl Networked for Transaction {
    fn network(&self) -> &Network {
        self.id.network()
    }
}

impl Transaction {
    /// Drops its legs of wallet indexes not in `ours` (index ids).
    pub(crate) fn keep(&mut self, ours: &BTreeSet<String>) {
        self.legs
            .retain(|leg| ours.contains(leg.wallet_index_id.as_ref()));
    }

    /// The transaction it was written from, with its kept legs; its
    /// `expires_height` is its transaction index's, not kept here.
    ///
    /// # Errors
    ///
    /// When a stored value does not decode.
    pub(crate) fn transaction(self) -> error::Result<base::Transaction> {
        Ok(base::Transaction {
            id: base::TransactionId::new(self.id.network, self.txid),
            state: decode_state(self.state, self.reason.as_deref())?,
            order: self.order.map(uint).transpose()?,
            legs: self
                .legs
                .into_iter()
                .map(Leg::leg)
                .collect::<error::Result<Vec<_>>>()?,
            bytes: self.bytes,
            expires_height: None,
        })
    }
}

/// `transaction` as kept pending, with every leg (no block).
impl TryFrom<&base::Transaction> for Transaction {
    type Error = error::Error;

    fn try_from(transaction: &base::Transaction) -> error::Result<Self> {
        let network = &transaction.id.network;
        let id = TransactionId::new(network, &transaction.id.id)?;
        let legs = (0_u32..)
            .zip(&transaction.legs)
            .map(|(index, leg)| Leg::try_from((&id, index, leg)))
            .collect::<error::Result<_>>()?;
        let (state, reason) = encode_state(&transaction.state)?;
        Ok(Self {
            id,
            block: None,
            chain: network.chain.to_string(),
            network: network.name.clone(),
            txid: transaction.id.id.clone(),
            order: transaction.order.map(int).transpose()?,
            state,
            reason,
            bytes: transaction.bytes.clone(),
            broadcasted_at: None,
            position: None,
            legs,
        })
    }
}

/// Why a pending transaction is not kept: a wallet index it takes from
/// cannot back what it takes.
#[derive(Clone, Debug)]
pub(crate) enum Refused {
    /// It cannot spend what it takes, beyond what is in flight.
    Short,
    /// Index `.0` is not kept: nothing to spend.
    NotIndexed(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Short => formatter.write_str("insufficient-funds"),
            Self::NotIndexed(id) => write!(formatter, "not-indexed: the sender has no index {id}"),
        }
    }
}

impl std::error::Error for Refused {}

/// Failed precondition: the sender's state refuses it.
impl error::Classify for Refused {
    fn kind(&self) -> error::Kind {
        error::Kind::FailedPrecondition
    }
}

/// The `transaction` table's statements.
pub(crate) mod db {
    #[allow(clippy::wildcard_imports, reason = "the model file's own items")]
    use super::*;
    use dsql::{Conn, Page, prelude::RunQueryDsl};

    use diesel::{dsl::sql, sql_types::Bool};

    // The same non-null page key on both backends. SQLite needs named
    // generated columns to seek a *tuple* on an expression index.
    const POSITION: &str = dsql::choose!([sqlite] => "page_position", [pg] => "COALESCE(position,9223372036854775807)");
    const IN_BLOCK: &str =
        dsql::choose!([sqlite] => "page_order", [pg] => r#"COALESCE("order",0)"#);
    const BROADCAST: &str =
        dsql::choose!([sqlite] => "page_broadcast", [pg] => "COALESCE(broadcasted_at,0)");

    /// Keeps pending `transaction`, this server's send, with its legs of kept wallet indexes (the others are dropped
    /// from it); a no-op when its txid is kept, pending or mined. Its
    /// `broadcasted_at` is `at` (Unix ms) unless it has one (a version kept
    /// again). Its outgoing legs count as spent until it is mined or
    /// forgotten. In one transaction (the caller's, when in one): the
    /// insert, the funds check and the legs.
    ///
    /// # Errors
    ///
    /// [`Refused`] when a wallet index it takes from (every leg counts,
    /// kept or not) is not kept, or cannot spend what it takes beyond what
    /// is in flight (the write rolls back, the row with it); when a value
    /// does not decode or the write fails.
    pub(crate) async fn insert_pending(
        conn: &mut Conn,
        transaction: &mut Transaction,
        at: i64,
    ) -> error::Result<()> {
        dsql::begin(conn, async |conn| {
            transaction.broadcasted_at.get_or_insert(at);
            let added = diesel::insert_into(transactions::table)
                .values(&*transaction)
                .on_conflict_do_nothing()
                .execute(conn)
                .await?;
            if added == 0 {
                return Ok(());
            }
            // Checked before its own legs count, in one read over its indexes;
            // failing rolls the write back.
            let mut takes = BTreeMap::<String, Decimal>::new();
            for leg in &transaction.legs {
                *takes
                    .entry(leg.wallet_index_id.clone().into())
                    .or_insert_with(Decimal::zero) += leg.signed()?;
            }
            let ours: BTreeMap<String, wallet_index::db::Spending> =
                wallet_index::db::find_spending(conn, takes.keys().collect())
                    .await?
                    .into_iter()
                    .map(|index| (index.id.clone(), index))
                    .collect();
            for (id, takes) in &takes {
                if *takes >= Decimal::zero() {
                    continue;
                }
                ensure!(sender(&ours, id)?.can_spend(takes.clone()), Refused::Short);
            }
            // A counterparty this server does not index leaves no leg.
            let ours = ours.into_keys().collect();
            transaction.keep(&ours);
            leg::db::insert(conn, transaction.legs.clone()).await?;
            Ok(())
        })
        .await
    }

    /// Index `id` of `kept`, which a send takes from.
    ///
    /// # Errors
    ///
    /// [`Refused`] unless it is kept. Paused or without data, it may
    /// still send: the key, not the index, spends.
    fn sender<'a>(
        kept: &'a BTreeMap<String, wallet_index::db::Spending>,
        id: &str,
    ) -> error::Result<&'a wallet_index::db::Spending> {
        Ok(kept
            .get(id)
            .ok_or_else(|| Refused::NotIndexed(id.to_owned()))?)
    }

    /// Marks transaction `id`, kept pending, mined at `position` with its
    /// outcome (state succeeded, or reverted without a reason), as the
    /// chain's `Confirmer` judged it: no block is kept for it. A reorg's
    /// [`update_pending_from`] sets it pending again.
    ///
    /// # Errors
    ///
    /// When a value is out of range or the write fails.
    pub(crate) async fn update_mined(
        conn: &mut Conn,
        id: impl AsRef<str>,
        position: u64,
        reverted: bool,
    ) -> error::Result<()> {
        diesel::update(
            transactions::table
                .find(id.as_ref())
                .filter(transactions::block.is_null()),
        )
        .set((
            transactions::position.eq(int(position)?),
            transactions::state.eq(if reverted { 2 } else { 1 }),
        ))
        .execute(conn)
        .await?;
        Ok(())
    }

    /// Keeps mined `transaction`'s row: a pending or earlier mined row
    /// takes its values, but `broadcasted_at` (this server's send stays
    /// one).
    ///
    /// # Errors
    ///
    /// When a write fails.
    pub(crate) async fn upsert(conn: &mut Conn, transaction: &Transaction) -> error::Result<()> {
        error::ensure!(
            transaction.block.is_some() && transaction.position.is_some(),
            Internal,
            "a mined transaction has no block"
        );
        diesel::insert_into(transactions::table)
            .values(transaction)
            .on_conflict(transactions::id)
            .do_update()
            .set(transaction)
            .execute(conn)
            .await?;
        Ok(())
    }

    /// `network`'s transactions mined at or above `from`.
    macro_rules! mined_from {
        ($network:expr, $from:expr) => {
            transactions::table
                .filter(transactions::chain.eq($network.chain.as_str()))
                .filter(transactions::network.eq(&$network.name))
                .filter(transactions::position.ge($from))
        };
    }

    /// Deletes `network`'s transactions mined at or above `from` that this
    /// server did not broadcast (`broadcasted_at` NULL): a reorg's, their
    /// legs with them (the `leg.transaction` cascade); they come back when
    /// the new fork is read. How many.
    pub(crate) async fn delete_unbroadcast_from(
        conn: &mut Conn,
        network: &Network,
        from: i64,
    ) -> QueryResult<usize> {
        diesel::delete(mined_from!(network, from).filter(transactions::broadcasted_at.is_null()))
            .execute(conn)
            .await
    }

    /// Sets `network`'s transactions mined at or above `from` pending (no
    /// block, position or order, state pending): a reorg's, once only this
    /// server's sends are left there, so their spend stays counted while
    /// they may land in the new fork. How many.
    pub(crate) async fn update_pending_from(
        conn: &mut Conn,
        network: &Network,
        from: i64,
    ) -> QueryResult<usize> {
        diesel::update(mined_from!(network, from))
            .set((
                transactions::block.eq(None::<String>),
                transactions::position.eq(None::<i64>),
                transactions::order.eq(None::<i64>),
                transactions::state.eq(0),
                transactions::reason.eq(None::<String>),
            ))
            .execute(conn)
            .await
    }

    /// Persisted parent columns. Only hydrated transactions leave this module.
    #[derive(Queryable)]
    struct Header {
        id: TransactionId,
        block: Option<BlockId>,
        chain: String,
        network: String,
        txid: String,
        order: Option<i64>,
        state: i32,
        reason: Option<String>,
        bytes: Vec<u8>,
        broadcasted_at: Option<i64>,
        position: Option<i64>,
    }

    /// Ordered legs restricted to the selected parents.
    pub(crate) fn legs_query(ids: Vec<&str>) -> schema::leg::BoxedQuery<'_, dsql::Backend> {
        use schema::leg as l;
        l::table
            .filter(l::transaction.eq_any(ids))
            .order((l::transaction, l::leg_index))
            .into_boxed()
    }

    // One full API page per leg query, below SQLite's legacy 999 bind limit.
    // In particular, find_sent_by does not limit the number of parents.
    const LEG_BATCH: usize = 500;

    async fn hydrate(conn: &mut Conn, rows: Vec<Header>) -> QueryResult<Vec<Transaction>> {
        let mut by_parent = BTreeMap::<String, Vec<Leg>>::new();
        for batch in rows.chunks(LEG_BATCH) {
            let ids = batch.iter().map(|row| row.id.as_ref()).collect();
            for leg in legs_query(ids).load::<Leg>(conn).await? {
                if let Some(id) = &leg.transaction {
                    by_parent
                        .entry(id.as_ref().to_owned())
                        .or_default()
                        .push(leg);
                }
            }
        }
        Ok(rows
            .into_iter()
            .map(|h| Transaction {
                legs: by_parent.remove(h.id.as_ref()).unwrap_or_default(),
                id: h.id,
                block: h.block,
                chain: h.chain,
                network: h.network,
                txid: h.txid,
                order: h.order,
                state: h.state,
                reason: h.reason,
                bytes: h.bytes,
                broadcasted_at: h.broadcasted_at,
                position: h.position,
            })
            .collect())
    }

    /// Transaction `id` with its kept legs; not found unless kept.
    pub(crate) async fn get(conn: &mut Conn, id: impl AsRef<str>) -> QueryResult<Transaction> {
        dsql::read(conn, async |conn| {
            let row = transactions::table
                .find(id.as_ref())
                .first::<Header>(conn)
                .await?;
            hydrate(conn, vec![row])
                .await?
                .pop()
                .ok_or(diesel::result::Error::NotFound)
        })
        .await
    }

    /// Of every network: how many transactions are kept mined, how many
    /// of those reverted, and how many are pending.
    pub(crate) async fn count(conn: &mut Conn) -> QueryResult<(i64, i64, i64)> {
        use diesel::{
            dsl::{case_when, count, sum},
            sql_types::Integer,
        };

        let one = || 1.into_sql::<Integer>();
        let reverted = transactions::block
            .is_not_null()
            .and(transactions::state.eq(2));
        let (mined, reverted, pending): (i64, Option<i64>, Option<i64>) = transactions::table
            .select((
                count(transactions::block),
                sum(case_when(reverted, one())),
                sum(case_when(transactions::block.is_null(), one())),
            ))
            .get_result(conn)
            .await?;
        Ok((mined, reverted.unwrap_or(0), pending.unwrap_or(0)))
    }

    /// How many kept transactions of every network are mined in blocks
    /// stamped in each hour from `since` (Unix seconds) on, as
    /// (hour, count); hour 0 starts at `since`.
    pub(crate) async fn count_by_hour(conn: &mut Conn, since: i64) -> QueryResult<Vec<(i64, i64)>> {
        use crate::models::schema::block;
        transactions::table
            .inner_join(block::table.on(block::id.nullable().eq(transactions::block)))
            .filter(block::timestamp.ge(since))
            .group_by(diesel::dsl::sql::<BigInt>("hour"))
            .select((
                diesel::dsl::sql::<BigInt>("(block.timestamp - ")
                    .bind::<BigInt, _>(since)
                    .sql(") / 3600 AS hour"),
                diesel::dsl::count_star(),
            ))
            .load(conn)
            .await
    }

    /// At most `page.limit` transactions of `network`, pending or mined,
    /// with their legs, newest first: pending by `broadcasted_at`,
    /// then mined by (position, `order`); after `page.after` when given.
    pub(crate) async fn find_page(
        conn: &mut Conn,
        network: &Network,
        page: Page<Key>,
    ) -> QueryResult<Vec<Transaction>> {
        dsql::read(conn, async |conn| {
            let rows = page_query(network, page).load(conn).await?;
            hydrate(conn, rows).await
        })
        .await
    }

    /// Network page of transaction headers before hydration.
    pub(crate) fn page_query(
        network: &Network,
        page: Page<Key>,
    ) -> transactions::BoxedQuery<'_, dsql::Backend> {
        use transactions as t;

        let mut query = t::table
            .filter(t::chain.eq(network.chain.as_str()))
            .filter(t::network.eq(&network.name))
            .order((
                sql::<BigInt>(POSITION).desc(),
                sql::<BigInt>(IN_BLOCK).desc(),
                sql::<BigInt>(BROADCAST).desc(),
                t::txid.desc(),
            ))
            .limit(page.limit)
            .into_boxed();
        // A row comparison is one contiguous range in the expression index.
        // Expanding it to independent OR branches can require a bitmap scan and sort.
        if let Some((position, order, broadcasted_at, txid)) = page.after {
            query = query.filter(
                sql::<Bool>(&format!("({POSITION},{IN_BLOCK},{BROADCAST},txid) < ("))
                    .bind::<BigInt, _>(position)
                    .sql(",")
                    .bind::<BigInt, _>(order)
                    .sql(",")
                    .bind::<BigInt, _>(broadcasted_at)
                    .sql(",")
                    .bind::<Text, _>(txid)
                    .sql(")"),
            );
        }
        query
    }

    /// At most `page.limit` pending transactions of `network` (its mempool),
    /// with their legs, oldest broadcast first; after `page.after` when
    /// given.
    pub(crate) async fn find_pending_page(
        conn: &mut Conn,
        network: &Network,
        page: Page<Key>,
    ) -> QueryResult<Vec<Transaction>> {
        dsql::read(conn, async |conn| {
            let rows = pending_page_query(network, page).load(conn).await?;
            hydrate(conn, rows).await
        })
        .await
    }

    /// Pending page of transaction headers before hydration.
    pub(crate) fn pending_page_query(
        network: &Network,
        page: Page<Key>,
    ) -> transactions::BoxedQuery<'_, dsql::Backend> {
        use transactions as t;

        let mut query = t::table
            .filter(t::chain.eq(network.chain.as_str()))
            .filter(t::network.eq(&network.name))
            .filter(t::block.is_null())
            .order((sql::<BigInt>(BROADCAST), t::txid))
            .limit(page.limit)
            .into_boxed();
        if let Some((_, _, broadcasted_at, txid)) = page.after {
            query = query.filter(
                sql::<Bool>(&format!("({BROADCAST},txid) > ("))
                    .bind::<BigInt, _>(broadcasted_at)
                    .sql(",")
                    .bind::<Text, _>(txid)
                    .sql(")"),
            );
        }
        query
    }

    /// At most `page.limit` transactions of block `block` (an id), with
    /// their legs, in block order; after `page.after` when given.
    pub(crate) async fn find_by_block_page(
        conn: &mut Conn,
        block: impl AsRef<str>,
        page: Page<Key>,
    ) -> QueryResult<Vec<Transaction>> {
        dsql::read(conn, async |conn| {
            let rows = by_block_page_query(block.as_ref(), page).load(conn).await?;
            hydrate(conn, rows).await
        })
        .await
    }

    /// Block page of transaction headers before hydration.
    pub(crate) fn by_block_page_query(
        block: &str,
        page: Page<Key>,
    ) -> transactions::BoxedQuery<'_, dsql::Backend> {
        use transactions as t;

        let mut query = t::table
            .filter(t::block.eq(block))
            .order((sql::<BigInt>(IN_BLOCK), t::txid))
            .limit(page.limit)
            .into_boxed();
        if let Some((_, order, _, txid)) = page.after {
            query = query.filter(
                sql::<Bool>(&format!("({IN_BLOCK},txid) > ("))
                    .bind::<BigInt, _>(order)
                    .sql(",")
                    .bind::<Text, _>(txid)
                    .sql(")"),
            );
        }
        query
    }

    /// The pending transactions `sender` pays from (a leg of it spent,
    /// burned or a fee), with their legs.
    pub(crate) async fn find_sent_by(
        conn: &mut Conn,
        sender: &base::Address,
    ) -> QueryResult<Vec<Transaction>> {
        use schema::leg;
        use transactions as t;

        dsql::read(conn, async |conn| {
            let pays = leg::table
                .filter(leg::transaction.eq(t::id.nullable()))
                .filter(leg::address.eq(&sender.value))
                .filter(leg::kind.eq_any([1, 2, 4]));
            let rows = t::table
                .filter(t::chain.eq(sender.network.chain.as_str()))
                .filter(t::network.eq(&sender.network.name))
                .filter(t::block.is_null())
                .filter(diesel::dsl::exists(pays))
                .load(conn)
                .await?;
            hydrate(conn, rows).await
        })
        .await
    }

    /// Deletes the pending transactions `ids`, their legs with them (the
    /// schema's cascade): their funds and coins are free again. A mined one
    /// is kept. The ids it deleted.
    pub(crate) async fn delete_pending(
        conn: &mut Conn,
        ids: &[impl AsRef<str>],
    ) -> QueryResult<Vec<String>> {
        let ids: Vec<&str> = ids.iter().map(AsRef::as_ref).collect();
        diesel::delete(
            transactions::table
                .filter(transactions::id.eq_any(ids))
                .filter(transactions::block.is_null()),
        )
        .returning(transactions::id)
        .load(conn)
        .await
    }

    /// The ids of the pending transactions wallet index `index` sends (a
    /// leg of it spent, burned or a fee): what a jump forgets, as one mined
    /// in its gap is never read.
    pub(crate) async fn find_sent(
        conn: &mut Conn,
        index: impl AsRef<str>,
    ) -> QueryResult<Vec<String>> {
        schema::leg::table
            .filter(schema::leg::wallet_index_id.eq(index.as_ref()))
            .filter(schema::leg::block.is_null())
            .filter(schema::leg::kind.eq_any([1, 2, 4]))
            .select(schema::leg::transaction.assume_not_null())
            .distinct()
            .load(conn)
            .await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json, value::Serializer};

    use super::shown_reason;

    #[test]
    fn a_stored_reason_is_shown_decoded() {
        let shown = |stored: Option<&str>| -> Value {
            shown_reason(&stored.map(str::to_owned), Serializer).expect("a value")
        };
        assert_eq!(shown(Some(r#""reverted""#)), json!("reverted"));
        assert_eq!(shown(Some(r#"{"other":"x"}"#)), json!(r#"{"other":"x"}"#));
        assert_eq!(shown(None), Value::Null);
    }
}
