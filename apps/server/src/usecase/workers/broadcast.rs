//! The broadcast job (designs 066, 084, 085, 087): one per [`SendIntent`],
//! one payment, owned until it is resolved. It locks its sender on its
//! network (`chain:network.address`), so a sender's runs go one at a time,
//! and a trigger round (the whole network) never runs beside one. Several
//! payments are several jobs.
//!
//! Its states, and what moves each (084, Resolution):
//!
//! - **new** (no state): signed at its fee level and, in one write, held
//!   beyond what is in flight, recorded pending,
//!   watched by its transaction index, the job's state saved → **recorded**.
//!   Short of funds, a sender index missing, an invalid payment: nothing
//!   recorded, failed (never on chain).
//! - **recorded** (not sent): broadcast once. Refused by every node →
//!   *refused*. Accepted, or no sure answer → **sent**.
//! - **sent**: checked every [`Tracking::check`] by the transaction index
//!   of each version sent, which the indexer moves with every block:
//!   - a version found above the final block, or not read that far:
//!     waits (no resend, no bump); the spend stays held. Mined is not done:
//!     a reorg takes the block back, its transaction pending again with its
//!     spend held, and its index reads again → missing;
//!   - in none of the blocks read since it was sent: sent again;
//!   - missing [`Tracking::bump_after`] blocks past the current version's
//!     broadcast (never one that expires) → **bumped**
//!     while [`Tracking::max_bumps`] allows, at the job's fee level and at
//!     least the chain's step up; refused by every node: undone;
//!   - due again with no bump left, or the bump not signable (the fee cap,
//!     short of change, or of funds) → **cancelling**: a cancel in its slot,
//!     paying nothing but a fee back to the sender, at least a tenth over the
//!     last version (Ethereum: zero to itself at the nonce; Bitcoin: the
//!     coins back, RBF), watched as a version; due again, a cancel again a
//!     tenth up. No cancel signable either (the fee cap, a chain that cannot
//!     cancel) → the same bytes again, the job's reason `stuck`, checked on;
//!   - a version found in a final block → *final* (the payment) or
//!     *cancelled* (a cancel); found reverted there → *reverted*;
//!   - a version that can never land (Solana: its index read through the
//!     confirmed position, not found, and the height of the newest kept
//!     block at or below it above its `expires_height`;
//!     [`TransactionIndex::expired`]) is dropped in one
//!     write: its pending row, its legs and its index, so its spend is
//!     released. Another version still pending: watched on. None left: a
//!     new version signed on a fresh blockhash a tenth up, recorded as any
//!     (its own funds check; short: *expired*, `insufficient-funds`) and
//!     sent by the next run, while [`Tracking::max_bumps`] allows; else
//!     *expired*;
//!   - its index given up or gone (a jump read past it unseen) →
//!     *forgotten*.
//!
//! A network whose every node is disabled: any run waits a check and goes
//! again, [`NO_ENABLED_ENDPOINT`] its reason; it never fails for it.
//!
//! Terminal: *final* (done), *reverted*, *expired*, *refused*, *cancelled*,
//! *forgotten* (failed). Every other state is checked again. Bumps off
//! (`max_bumps` 0), or a job queued before its builder's state was kept:
//! never bumped nor cancelled, sent again until it resolves.
//!
//! The job's end, in one write: the payment's pending rows (every version
//! not mined) go with their legs, so what never landed frees its
//! funds; a mined version (the landed one, a reverted one's fee, a landed
//! cancel's fee) stays chain history; every version's transaction index is
//! deleted; the job's state keeps the outcome, the reason and every txid
//! sent: the only record. A rerun never builds again. Between checks a job
//! blocks nobody, so the sender's next payment runs.

use error::Wrap as _;
use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use base::{
    Address, Asset, Chain, Decimal, Fee, FeeLevel, IntoIndex as _, Network, Reason, Signer,
    Tracking, TransactionError, TransactionErrorKind, TransactionIndex, TransactionIndexTarget,
    TransactionStatus, Transfer, WalletFactory,
};
use dsql::Conn;
use error::{Context as _, ResultExt as _, bail};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tasks::{Ack, Context, Job, Policy, Topic, Worker, millis};
use tracing::Instrument as _;

use super::TIMEOUT;

/// The longest run, below the executor's [`TIMEOUT`]: see [`Broadcast::cut`].
const RUN: Duration = Duration::from_secs(TIMEOUT.as_secs() - 5);
use crate::{
    db::Db,
    models::{
        Task as Row, block, int, network_index, task,
        task_job::{Outcome, Progress},
        transaction,
        transaction::{Transaction, TransactionId},
        transaction_index,
        transaction_index::Why,
        wallet,
        wallet::WalletId,
    },
    usecase::{NO_ENABLED_ENDPOINT, Served as _, indexes::transaction as transaction_indexes},
};

/// The job kind.
pub(crate) const KIND: &str = "broadcast";

/// What a caller enqueues: one payment of one asset from one kept wallet,
/// and nothing else.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct SendIntent {
    /// The sender's chain.
    pub(crate) chain: String,
    /// The sender's network.
    pub(crate) network: String,
    /// The sender's canonical address.
    pub(crate) address: String,
    /// The asset id within the network.
    pub(crate) asset: String,
    /// The canonical recipient address in the sender's network.
    pub(crate) to: String,
    /// Exact atomic units, canonical decimal text.
    pub(crate) amount: String,
    /// How fast it should land; `normal` when absent.
    #[serde(default)]
    pub(crate) fee: FeeLevel,
}

impl SendIntent {
    /// The sending wallet's address.
    pub(crate) fn sender(&self) -> Address {
        let network = Network::new(Chain::new(&self.chain), &self.network);
        Address::new(network, &self.address)
    }

    /// The asset it sends.
    fn asset(&self) -> Asset {
        Asset {
            network: self.sender().network,
            id: self.asset.clone(),
        }
    }
}

/// The broadcast worker: the container that signs and sends, and the
/// database that records.
pub(crate) struct Broadcast {
    container: Arc<base::Container<crate::usecase::Transport>>,
    db: Db,
}

/// Why a run cannot go on now.
enum Stop {
    /// Transient: the run is tried again.
    Retry(String),
    /// The payment can never go out: the job fails.
    Fail(String),
}

impl From<error::Error> for Stop {
    fn from(error: error::Error) -> Self {
        Self::Retry(format!("{error:#}"))
    }
}

/// A builder's failure: transient ones retry, the rest fail.
impl From<TransactionError> for Stop {
    fn from(error: TransactionError) -> Self {
        if error.kind.retryable() {
            Self::Retry(error.message)
        } else {
            Self::Fail(format!("invalid: {}", error.message))
        }
    }
}

/// What the one send came to.
enum Sent {
    /// A node accepted it.
    Accepted,
    /// No sure answer: a node may hold it (why).
    Unsure(String),
    /// Mined before it was sent: nothing to send.
    Mined,
    /// Every node refused it (why).
    Refused(String),
    /// Forgotten before it was sent.
    Forgotten,
}

/// What to do next for a sent payment.
#[derive(Debug, PartialEq, Eq)]
enum WatchAction {
    /// Not known yet: checked again later.
    Wait,
    /// Missing, no bump due: the same bytes sent again.
    Resend,
    /// Missing for `bump_after` blocks: a higher fee, or a cancel.
    Bump,
    /// These versions can never land, another is still pending: dropped.
    Discard(Vec<TransactionId>),
    /// These versions can never land, none is left: a new one signed.
    Renew(Vec<TransactionId>),
    /// Ended with this outcome; the reason it failed, none when paid.
    Finish(Outcome, Option<&'static str>),
}

/// What a bump came to.
enum Bumped {
    /// The replacement is current and sent; why not surely (a node's doubt).
    Sent(Option<String>),
    /// Every node refused the replacement (why): undone, the old version
    /// current again.
    Refused(String),
    /// No replacement, not even a cancel (why): the fee cap, or a chain
    /// that cannot cancel.
    Stuck(String),
}

impl Broadcast {
    /// Signs and sends through `container`, records in `db`.
    pub(crate) const fn new(
        container: Arc<base::Container<crate::usecase::Transport>>,
        db: Db,
    ) -> Self {
        Self { container, db }
    }

    /// How `network`'s payments are checked and bumped; while it is not
    /// built, checked every minute and never bumped.
    fn tracking(&self, network: &Network) -> Tracking {
        self.container
            .service(network)
            .map(|service| service.tracking)
            .unwrap_or_default()
    }

    /// Step 1: signs the payment and, in one write, records it watched by
    /// its transaction index: the job's state from then on.
    async fn build(&self, task: &mut Context<'_, SendIntent, Progress>) -> Result<Progress, Stop> {
        let (signed, builder) = self.sign(task.input()).await?;
        let index = self.index(&signed).await?;
        let progress = Progress {
            txid: signed.id.id.clone(),
            sent: false,
            replaced: Vec::new(),
            bumps: 0,
            builder: Some(builder),
            cancels: Vec::new(),
            outcome: None,
            reason: None,
        };
        let mut pending = Transaction::try_from(&signed)?;
        let recorded = self.record(task, progress.clone(), async |tx| {
            transaction_indexes::record(tx, &mut pending, &index).await
        });
        if let Err(refused) = recorded.await? {
            bail!(Stop::Fail(refused.to_string()));
        }
        Ok(progress)
    }

    /// The factory of `sender`'s network and the signer of its kept key.
    ///
    /// # Errors
    ///
    /// `InvalidAddress` when `sender` is no kept wallet with a key; an
    /// unbuilt network; the database.
    async fn keyed(&self, sender: &Address) -> error::Result<(Arc<dyn WalletFactory>, Signer)> {
        let factory = self.container.service(sender)?.wallets.factory.clone();
        let id = WalletId::of(sender)?;
        let signer = dsql::with_conn(&self.db, async |c| {
            wallet::db::get_signer(c, &id).await.optional()
        })
        .await?
        .flatten()
        .ok_or_else(|| {
            ::error::Error::invalid_argument("no keyed wallet of this address")
                .with_reason("invalid_address")
        })?;
        Ok((factory, signer))
    }

    /// The payment of `intent`, signed by the kept wallet of its sender at
    /// its fee level, and its builder's state.
    async fn sign(&self, intent: &SendIntent) -> Result<(base::Transaction, Value), Stop> {
        let sender = intent.sender();
        let (factory, signer) = self
            .keyed(&sender)
            .await
            .map_err(|error| match error.kind {
                error::Kind::NotFound | error::Kind::InvalidArgument => {
                    Stop::Fail(format!("invalid: {}", error.message))
                }
                _ => Stop::from(error),
            })?;
        let amount = intent
            .amount
            .parse::<Decimal>()
            .map_err(|_| Stop::Fail("invalid: amount is not a decimal".into()))?;
        let to = Address::new(sender.network, intent.to.clone());
        let mut builder = factory.transaction(&intent.asset())?;
        builder.with_default_source(signer);
        builder.from_transfer(Transfer::new(to, amount))?;
        builder.with_fee(Fee::Set(intent.fee));
        let signed = builder.sign().await?;
        Ok((signed, builder.save()?))
    }

    /// The index `signed` is watched with (085): from the tip now, until
    /// its `expires_height` when it has one.
    async fn index(&self, signed: &base::Transaction) -> error::Result<TransactionIndex> {
        let chain = self.container.service(&signed.id)?.indexer.chain();
        let target = TransactionIndexTarget::new(chain, signed.id.clone());
        let target = match signed.expires_height {
            Some(height) => target.with_expires_height(height),
            None => target,
        };
        target.index().await
    }

    /// In one write: `write` (the payment's rows), then the job stored with
    /// `progress` as its state, while the run still holds it; then saved on
    /// `task` too, so the run's outcome carries it. Why not, and nothing
    /// written, when `write` finds a sender cannot back it.
    async fn record(
        &self,
        task: &mut Context<'_, SendIntent, Progress>,
        progress: Progress,
        write: impl AsyncFnOnce(&mut Conn) -> error::Result<()>,
    ) -> error::Result<Result<(), transaction::Refused>> {
        let job = task.job();
        let row = Row::try_from(&Job {
            state: Some(serde_json::to_value(&progress).wrap(error::Kind::Internal)?),
            ..job.clone()
        })?;
        let (id, attempt) = (
            int(job.id.0)?,
            i32::try_from(job.attempts).wrap(error::Kind::Internal)?,
        );
        let now = i64::try_from(tasks::now()).wrap(error::Kind::Internal)?;
        let mut conn = self.db.conn().await?;
        let recorded = dsql::begin(&mut conn, async |tx| {
            // A refusal rolls the write back: nothing recorded.
            write(tx).await?;
            error::ensure!(
                task::db::update(tx, id, attempt, &row, now).await?,
                Aborted,
                "the run has ended"
            );
            Ok::<_, error::Error>(())
        })
        .await;
        drop(conn);
        if let Err(error) = recorded {
            return error::on!(error, {
                transaction::Refused as refused => Ok(Err(refused.clone())),
                _ => Err(error),
            });
        }
        task.save(progress).await?;
        Ok(Ok(()))
    }

    /// Step 2: broadcasts recorded `txid` once; whether a node accepted it
    /// is the job's state (`sent`).
    async fn send(&self, network: &Network, txid: &str) -> error::Result<Sent> {
        let Some(kept) = self.kept(network, txid).await? else {
            return Ok(Sent::Forgotten);
        };
        if kept.block.is_some() {
            return Ok(Sent::Mined);
        }
        Ok(
            match self
                .container
                .broadcast(network, &kept.transaction()?)
                .await
            {
                Ok(()) => Sent::Accepted,
                Err(error) if error.kind.retryable() => Sent::Unsure(error.message),
                Err(error) if error.kind == TransactionErrorKind::Rejected => {
                    Sent::Refused(refused(&error))
                }
                Err(error) => Sent::Refused(format!("invalid: {}", error.message)),
            },
        )
    }

    /// Step 3: what to do next for `progress`, by the transaction
    /// index of each version sent (085): any version may land. A version
    /// expired (Solana) by the height of the newest kept block at or below
    /// the confirmed position ([`TransactionIndex::expired`]); none kept
    /// there: none expired yet.
    async fn watch(
        &self,
        network: &Network,
        progress: &Progress,
        tracking: Tracking,
    ) -> error::Result<WatchAction> {
        let ids = progress.ids(network)?;
        let mut conn = self.db.conn().await?;
        let (indexes, height) = dsql::read(&mut conn, async |tx| {
            let mut indexes = Vec::with_capacity(ids.len());
            for id in &ids {
                indexes.push(transaction_index::db::get(tx, id).await.optional()?);
            }
            let confirmed = network_index::db::get_confirmed(tx, network)
                .await
                .optional()?;
            let height = match confirmed {
                Some(confirmed) => block::db::get_height_at_or_below(tx, network, confirmed)
                    .await
                    .optional()?,
                None => None,
            };
            Ok::<_, error::Error>((indexes, height))
        })
        .await?;
        drop(conn);
        let height = height.and_then(|height| u64::try_from(height).ok());
        let versions: Vec<_> = ids.into_iter().zip(indexes).collect();
        Ok(decide_watch(progress, tracking, &versions, height))
    }

    /// Sends pending `txid` again; the answer decides nothing. `false` once
    /// it is no longer kept.
    async fn resend(&self, network: &Network, txid: &str) -> error::Result<bool> {
        let Some(kept) = self.kept(network, txid).await? else {
            return Ok(false);
        };
        let _ignored = self
            .container
            .broadcast(network, &kept.transaction()?)
            .await;
        Ok(true)
    }

    /// Step 4: replaces the current version of `progress` with one at a
    /// higher fee ([`Self::replacement`]): a bump while bumps are left, else
    /// (or when a bump cannot be signed or funded) a cancel; a cancel's is a
    /// cancel again. Recorded in its place in one write
    /// ([`transaction_indexes::replace`], the job's state with it), then
    /// sent once. Refused by every node: undone in one write
    /// ([`transaction_indexes::restore`]), the old version current again
    /// as it was kept.
    async fn bump(
        &self,
        task: &mut Context<'_, SendIntent, Progress>,
        network: &Network,
        progress: &Progress,
        tracking: Tracking,
    ) -> error::Result<Bumped> {
        let Some(state) = &progress.builder else {
            return Ok(Bumped::Stuck("no builder state to bump".into()));
        };
        let current = self
            .kept(network, &progress.txid)
            .await?
            .context("the current version is no longer kept")?;
        let mut cancel = !progress.cancels.is_empty() || progress.bumps >= tracking.max_bumps;
        let bumped = loop {
            let (next, builder) = match self.replacement(task.input(), state, cancel).await {
                Ok(next) => next,
                Err(error) if error.kind.retryable() => bail!(error),
                // At the fee cap, short of change, or a chain that cannot
                // replace: cancelled instead.
                Err(_) if !cancel => {
                    cancel = true;
                    continue;
                }
                Err(error) => return Ok(Bumped::Stuck(error.message)),
            };
            let index = self.index(&next).await?;
            let txid = next.id.id.clone();
            let bumped = Progress {
                txid: txid.clone(),
                sent: true,
                replaced: [progress.replaced.clone(), vec![progress.txid.clone()]].concat(),
                bumps: progress.bumps + u32::from(!cancel),
                builder: Some(builder),
                cancels: [
                    progress.cancels.clone(),
                    cancel.then_some(txid).into_iter().collect(),
                ]
                .concat(),
                ..progress.clone()
            };
            let (old, mut pending) = (current.id.clone(), Transaction::try_from(&next)?);
            let replaced = self.record(task, bumped.clone(), async |tx| {
                transaction_indexes::replace(tx, &old, &mut pending, &index).await
            });
            match replaced.await? {
                Ok(()) => break bumped,
                // Short of funds for the higher fee: a cancel pays only one.
                Err(_) if !cancel => cancel = true,
                Err(refused) => return Ok(Bumped::Stuck(refused.to_string())),
            }
        };
        let why = match self.send(network, &bumped.txid).await? {
            // Forgotten before it was sent: the next check finds it gone.
            Sent::Accepted | Sent::Mined | Sent::Forgotten => return Ok(Bumped::Sent(None)),
            Sent::Unsure(why) => return Ok(Bumped::Sent(Some(why))),
            Sent::Refused(why) => why,
        };
        let restored = Progress {
            bumps: bumped.bumps,
            ..progress.clone()
        };
        let (mut current, next) = (current, TransactionId::new(network, &bumped.txid)?);
        let undone = self.record(task, restored, async |tx| {
            transaction_indexes::restore(tx, &mut current, &next).await
        });
        if let Err(refused) = undone.await? {
            error::bail!(
                FailedPrecondition,
                "{why}; its undoing is refused: {refused}"
            );
        }
        Ok(Bumped::Refused(why))
    }

    /// Drops `versions`, which can never land, in one write: each one's
    /// pending row with its legs (their funds free again) and its
    /// index; the job's state as `progress`, while the run holds it.
    async fn discard(
        &self,
        task: &mut Context<'_, SendIntent, Progress>,
        progress: &Progress,
        versions: Vec<TransactionId>,
    ) -> error::Result<()> {
        let dropped = self.record(task, progress.clone(), async |tx| {
            delete(tx, &versions).await
        });
        dropped.await??;
        Ok(())
    }

    /// No version of `progress` left but `expired`: a new one signed by its
    /// builder on a fresh blockhash a tenth up and, in one write, `expired`
    /// dropped ([`delete`]) and the new one recorded as any (its own funds
    /// check, its index from the tip now), not sent yet: the job's state
    /// from then on. Short of funds: nothing written.
    async fn renew(
        &self,
        task: &mut Context<'_, SendIntent, Progress>,
        progress: &Progress,
        expired: Vec<TransactionId>,
    ) -> Result<(), Stop> {
        let Some(state) = &progress.builder else {
            bail!(Stop::Fail("expired".into()));
        };
        let (next, builder) = self.replacement(task.input(), state, false).await?;
        let index = self.index(&next).await?;
        let renewed = Progress {
            txid: next.id.id.clone(),
            sent: false,
            replaced: [progress.replaced.clone(), vec![progress.txid.clone()]].concat(),
            bumps: progress.bumps + 1,
            builder: Some(builder),
            ..progress.clone()
        };
        let mut pending = Transaction::try_from(&next)?;
        let recorded = self.record(task, renewed, async |tx| {
            delete(tx, &expired).await?;
            transaction_indexes::record(tx, &mut pending, &index).await
        });
        if let Err(refused) = recorded.await? {
            bail!(Stop::Fail(refused.to_string()));
        }
        Ok(())
    }

    /// The next version of the one whose builder saved `state`, signed by
    /// the kept wallet of `intent`'s sender at its fee level, the builder
    /// raising it at least its chain's step over its own, and its builder's
    /// state. Where the chain replaces ([`base::Replace`]): the same
    /// transfer in its slot (a bump), or zero to the sender when `cancel`;
    /// elsewhere (Solana) a new one after it expired, and no cancel.
    async fn replacement(
        &self,
        intent: &SendIntent,
        state: &Value,
        cancel: bool,
    ) -> Result<(base::Transaction, Value), TransactionError> {
        let (factory, signer) = self
            .keyed(&intent.sender())
            .await
            .map_err(TransactionError::unavailable)?;
        let mut builder = factory.transaction(&intent.asset())?;
        builder.with_default_source(signer);
        builder.load(state)?;
        builder.with_fee(Fee::Set(intent.fee));
        let sender = intent.sender();
        match builder.replaceable() {
            Some(replace) if cancel => replace.replace(Transfer::new(sender, Decimal::zero()))?,
            Some(replace) => {
                let amount = intent
                    .amount
                    .parse::<Decimal>()
                    .map_err(|_| TransactionError::failed("invalid: amount is not a decimal"))?;
                let to = Address::new(sender.network, intent.to.clone());
                replace.replace(Transfer::new(to, amount))?;
            }
            None if cancel => bail!(TransactionError::new(
                TransactionErrorKind::Unsupported,
                "this chain does not cancel a payment",
            )),
            None => {}
        }
        let next = builder.sign().await?;
        Ok((next, builder.save()?))
    }

    /// Transaction `txid` of `network` as kept, pending or mined; `None`
    /// once forgotten.
    async fn kept(&self, network: &Network, txid: &str) -> error::Result<Option<Transaction>> {
        let id = TransactionId::new(network, txid)?;
        dsql::with_conn(&self.db, async |c| {
            transaction::db::get(c, &id).await.optional()
        })
        .await
    }

    /// Ends the payment of `progress` as `outcome` with `ack`, in one
    /// write: every version's pending row deleted with its legs (a
    /// mined one stays), every version's transaction index deleted, and the
    /// job's state with the outcome and `ack`'s reason. `ack`, once written.
    async fn end(
        &self,
        task: &mut Context<'_, SendIntent, Progress>,
        progress: Progress,
        outcome: Outcome,
        ack: Ack,
    ) -> Ack {
        let network = task.input().sender().network;
        let ids = match progress.ids(&network) {
            Ok(ids) => ids,
            Err(error) => return Ack::from(error),
        };
        let ended = Progress {
            outcome: Some(outcome),
            reason: match &ack {
                Ack::Fail(why) => Some(why.clone()),
                _ => None,
            },
            ..progress
        };
        let txid = ended.txid.clone();
        let versions = ended.replaced.len() + 1;
        let written = self.record(task, ended, async |tx| delete(tx, &ids).await);
        match written.await {
            Ok(Ok(())) => {
                let name = serde_json::to_value(outcome).unwrap_or_default();
                let shown = name.as_str().unwrap_or("-");
                match outcome {
                    Outcome::Final => {
                        tracing::info!(target: crate::events::SEND_END_FINAL, txid, outcome = shown, versions);
                    }
                    Outcome::Refused | Outcome::Cancelled => {
                        tracing::warn!(target: crate::events::SEND_END_STOPPED, txid, outcome = shown, versions);
                    }
                    _ => {
                        tracing::error!(target: crate::events::SEND_END_FAILED, txid, outcome = shown, versions);
                    }
                }
                ack
            }
            Ok(Err(refused)) => Ack::Retry(refused.to_string()),
            Err(error) => Ack::from(error),
        }
    }
}

impl Worker for Broadcast {
    const KIND: &'static str = KIND;
    /// Four runs at once, each waiting its turn on its sender.
    const POLICY: Policy = Policy {
        concurrency: NonZeroUsize::new(4).unwrap(),
        timeout: TIMEOUT,
        ..Policy::DEFAULT
    };
    type Input = SendIntent;
    type State = Progress;

    /// `chain:network.address`: its sender on its network.
    fn topic(intent: &SendIntent) -> Option<Topic> {
        Topic::new([
            format!("{}:{}", intent.chain, intent.network),
            intent.address.clone(),
        ])
    }

    /// One run, in its network's span (inside the executor's job span) and
    /// its payment's (`wallet`: its sender): see the module.
    /// A run of a payment already recorded never runs out of attempts: its
    /// transient failure waits for the next check instead (`Again`, attempts
    /// cleared), so a signed payment always reaches its end. Before it is
    /// recorded nothing is held, and the policy's retries apply. The run is
    /// cut at [`RUN`], before the executor's timeout, so a slow run of a
    /// recorded payment waits for the next check too.
    async fn run(&self, mut task: Context<'_, SendIntent, Progress>) -> Ack {
        let network = task.input().sender().network;
        let span = crate::usecase::network_span(&network);
        let payment =
            span.in_scope(|| tracing::info_span!("payment", wallet = %task.input().address));
        let run = self.payment(&mut task).instrument(payment).instrument(span);
        let ack = match tokio::time::timeout(RUN, run).await {
            Ok(ack) => ack,
            Err(_elapsed) => self.cut(&mut task).await,
        };
        match ack {
            Ack::Retry(why) if task.job().state.is_some() => {
                Ack::Again(next_check(self.tracking(&network).check), Some(why))
            }
            ack => ack,
        }
    }
}

impl Broadcast {
    /// A run cut at [`RUN`]. Its record may have committed while the run was
    /// dropped before keeping it on `task`: the stored state is kept again,
    /// so the executor never writes the job back without it.
    async fn cut(&self, task: &mut Context<'_, SendIntent, Progress>) -> Ack {
        let timeout = Ack::Retry("timeout".into());
        let Ok(id) = int(task.job().id.0) else {
            return timeout;
        };
        let Ok(mut conn) = self.db.conn().await else {
            return timeout;
        };
        let stored = task::db::get_by_id(&mut conn, id).await;
        drop(conn);
        let progress = stored
            .ok()
            .and_then(|(_, row, _, _)| row.state)
            .and_then(|state| serde_json::from_str::<Progress>(&state).ok());
        if let Some(progress) = progress {
            // Kept on `task` even when the store refuses the write.
            let _kept = task.save(progress).await;
        }
        timeout
    }

    /// [`Worker::run`]'s work.
    async fn payment(&self, task: &mut Context<'_, SendIntent, Progress>) -> Ack {
        let network = task.input().sender().network;
        let tracking = self.tracking(&network);
        let again = |why: Option<String>| Ack::Again(next_check(tracking.check), why);

        // No node to call: waits, never fails for it.
        if !self.container.has_node(&network) {
            return again(Some(NO_ENABLED_ENDPOINT.to_owned()));
        }
        // 1. Build: sign, record and watch.
        let mut progress = match task.state().cloned() {
            Some(progress) => progress,
            None => match self
                .build(task)
                .instrument(tracing::info_span!("send.sign"))
                .await
            {
                Ok(progress) => {
                    let txid = &progress.txid;
                    tracing::info!(target: crate::events::SEND_SIGN_SIGNED, txid);
                    progress
                }
                Err(Stop::Retry(reason)) => {
                    tracing::warn!(target: crate::events::SEND_SIGN_RETRIED, reason);
                    return Ack::Retry(reason);
                }
                Err(Stop::Fail(reason)) => {
                    tracing::error!(target: crate::events::SEND_SIGN_FAILED, reason);
                    return Ack::Fail(reason);
                }
            },
        };

        // 2. Send, once.
        if !progress.sent {
            let span = tracing::info_span!("send.broadcast", txid = %progress.txid);
            let sent = self.send(&network, &progress.txid).instrument(span).await;
            let outcome = match &sent {
                Ok(Sent::Accepted) => "accepted",
                Ok(Sent::Unsure(_)) => "unsure",
                Ok(Sent::Mined) => "mined",
                Ok(Sent::Refused(_)) => "refused",
                Ok(Sent::Forgotten) => "forgotten",
                Err(_) => "retry",
            };
            let txid = &progress.txid;
            match &sent {
                Ok(Sent::Accepted | Sent::Mined) => {
                    tracing::info!(target: crate::events::SEND_BROADCAST_ACCEPTED, txid, outcome);
                }
                Ok(Sent::Refused(_) | Sent::Forgotten) => {
                    tracing::warn!(target: crate::events::SEND_BROADCAST_REFUSED, txid, outcome);
                }
                Ok(Sent::Unsure(_)) | Err(_) => {
                    tracing::warn!(target: crate::events::SEND_BROADCAST_UNSURE, txid, outcome);
                }
            }
            let why = match sent {
                Ok(Sent::Accepted | Sent::Mined) => None,
                Ok(Sent::Unsure(why)) => Some(why),
                Ok(Sent::Refused(why)) => {
                    return self
                        .end(task, progress, Outcome::Refused, Ack::Fail(why))
                        .await;
                }
                Ok(Sent::Forgotten) => {
                    let ack = Ack::Fail("forgotten".into());
                    return self.end(task, progress, Outcome::Forgotten, ack).await;
                }
                Err(error) => return Ack::from(error),
            };
            progress.sent = true;
            if let Err(error) = task.save(progress).await {
                return Ack::Retry(error.to_string());
            }
            return again(why);
        }

        // 3. Watch it resolve: any version sent.
        let watching = self.watch(&network, &progress, tracking);
        let watched = watching.instrument(tracing::info_span!("send.watch", txid = %progress.txid));
        let (outcome, ack) = match watched.await {
            Ok(WatchAction::Finish(outcome, reason)) => (
                outcome,
                reason.map_or(Ack::Done, |why| Ack::Fail(why.into())),
            ),
            Ok(WatchAction::Discard(versions)) => {
                let dropped = self.discard(task, &progress, versions).await;
                return again(dropped.err().map(|error| format!("{error:#}")));
            }
            // The new version is sent by the next run, at once.
            Ok(WatchAction::Renew(versions)) => match self.renew(task, &progress, versions).await {
                Ok(()) => return Ack::Again(tasks::now(), None),
                Err(Stop::Retry(why)) => return again(Some(why)),
                Err(Stop::Fail(why)) => (Outcome::Expired, Ack::Fail(why)),
            },
            Ok(WatchAction::Wait) => return again(None),
            Ok(WatchAction::Resend) => match self.resend(&network, &progress.txid).await {
                Ok(true) => return again(None),
                Ok(false) => (Outcome::Forgotten, Ack::Fail("forgotten".into())),
                Err(error) => return again(Some(format!("{error:#}"))),
            },
            // 4. Bump: a replacement at a higher fee in its place, or a
            //    cancel; none (stuck): the same bytes again.
            Ok(WatchAction::Bump) => {
                let bumped = self.bump(task, &network, &progress, tracking).await;
                let outcome = match &bumped {
                    Ok(Bumped::Sent(_)) => "sent",
                    Ok(Bumped::Refused(_)) => "refused",
                    Ok(Bumped::Stuck(_)) => "stuck",
                    Err(_) => "retry",
                };
                let now = task.state().unwrap_or(&progress);
                let txid = now.txid.clone();
                if now.cancels.contains(&txid) {
                    tracing::warn!(target: crate::events::SEND_CANCEL, txid, outcome);
                } else {
                    tracing::warn!(target: crate::events::SEND_BUMP, txid, outcome);
                }
                let why = match bumped {
                    Ok(Bumped::Sent(why)) => why,
                    Ok(Bumped::Refused(why)) => Some(why),
                    Ok(Bumped::Stuck(why)) => {
                        let _sent = self.resend(&network, &progress.txid).await;
                        Some(format!("stuck: {why}"))
                    }
                    Err(error) => Some(format!("{error:#}")),
                };
                return again(why);
            }
            Err(error) => return again(Some(format!("{error:#}"))),
        };
        self.end(task, progress, outcome, ack).await
    }
}

/// What to do next for `progress`, from one snapshot of its versions in the
/// order sent, each with its index if kept, by the first rule that holds: a
/// version landed, then expiry, then the current version (the last one).
fn decide_watch(
    progress: &Progress,
    tracking: Tracking,
    versions: &[(TransactionId, Option<TransactionIndex>)],
    height: Option<u64>,
) -> WatchAction {
    let indexed = || {
        versions
            .iter()
            .filter_map(|(id, index)| Some((id, index.as_ref()?)))
    };
    for (_, index) in indexed() {
        match index.status() {
            TransactionStatus::Final if progress.cancels.contains(&index.transaction.id) => {
                return WatchAction::Finish(Outcome::Cancelled, Some("cancelled"));
            }
            TransactionStatus::Final => return WatchAction::Finish(Outcome::Final, None),
            // Mined, as when landed; the money did not move.
            TransactionStatus::Reverted => {
                return WatchAction::Finish(Outcome::Reverted, Some("reverted"));
            }
            _ => {}
        }
    }

    let (expired, live): (Vec<_>, Vec<_>) =
        indexed().partition(|(_, index)| height.is_some_and(|height| index.expired(height)));
    if !expired.is_empty() {
        let ids = expired.iter().map(|&(id, _)| id.clone()).collect();
        if !live.is_empty() {
            return WatchAction::Discard(ids);
        }
        // A node's "not found" may come from a node without the history.
        // Renewing could pay twice.
        if expired
            .iter()
            .any(|(_, index)| index.progress.reason.as_deref() == Some(Why::Settled.as_str()))
        {
            return WatchAction::Finish(
                Outcome::Expired,
                Some("expired: not found only by a node's answer, not renewed"),
            );
        }
        if progress.bumps >= tracking.max_bumps {
            return WatchAction::Finish(Outcome::Expired, Some("expired"));
        }
        return WatchAction::Renew(ids);
    }

    let current = versions.last().and_then(|(_, index)| index.as_ref());
    let status = current.map(TransactionIndex::status);
    if live.is_empty() || status == Some(TransactionStatus::GivenUp) {
        return WatchAction::Finish(Outcome::Forgotten, Some("forgotten"));
    }
    // Not read that far, or an earlier version found above the final block
    // may land.
    let found = live.iter().any(|(_, index)| index.found.is_some());
    if status != Some(TransactionStatus::Missing) || found {
        return WatchAction::Wait;
    }
    // A bump at the limit can still try to cancel.
    let due = tracking.max_bumps > 0
        && progress.builder.is_some()
        && current.is_some_and(|index| index.bump_due(tracking.bump_after));
    if due {
        WatchAction::Bump
    } else {
        WatchAction::Resend
    }
}

/// Deletes versions `ids` in the caller's write: each one's pending row
/// with its legs (the `transaction` model; a mined one stays) and its
/// index (the `transaction_index` model).
async fn delete(conn: &mut Conn, ids: &[TransactionId]) -> error::Result<()> {
    transaction::db::delete_pending(conn, ids).await?;
    for id in ids {
        transaction_index::db::delete(conn, id).await?;
    }
    Ok(())
}

/// When the next check is due, `check` from now.
fn next_check(check: Duration) -> u64 {
    tasks::now().saturating_add(millis(check))
}

/// A refusal as a job's reason: `refused: {reason}: {node's text}`, e.g.
/// `refused: nonce-used: nonce too low`; a reason in the chain's own words
/// is the text already.
fn refused(error: &TransactionError) -> String {
    let named = match &error.reason {
        Some(Reason::InsufficientFunds) => "insufficient-funds",
        Some(Reason::NonceUsed) => "nonce-used",
        Some(Reason::FeeTooLow) => "fee-too-low",
        Some(Reason::Expired) => "expired",
        Some(Reason::Invalid) => "invalid",
        Some(Reason::Reverted) => "reverted",
        Some(Reason::Other(_)) | None => return format!("refused: {}", error.message),
    };
    format!("refused: {named}: {}", error.message)
}

#[cfg(test)]
mod tests {
    use base::{IndexState, Reason, TransactionError, TransactionErrorKind};

    use super::{
        Outcome, Progress, Tracking, TransactionIndex, WatchAction, Why, decide_watch, refused,
    };

    #[test]
    fn a_payment_watch_chooses_one_action_from_ordered_versions() {
        let network = crate::tests::support::scripted::network();
        let progress = Progress {
            txid: "cancel".into(),
            sent: true,
            replaced: vec!["payment".into()],
            bumps: 1,
            builder: Some(serde_json::json!({})),
            cancels: vec!["cancel".into()],
            outcome: None,
            reason: None,
        };
        let tracking = Tracking {
            max_bumps: 2,
            ..Tracking::default()
        };
        let index = |id, found, expires_height| TransactionIndex {
            transaction: base::TransactionId::new(network.clone(), id),
            broadcasted_at: 0,
            expires_height,
            found,
            reverted: false,
            progress: base::Progress {
                indexed_at: Some(1),
                ..base::Progress::default()
            },
            confirmed: Some(1),
        };
        let mut settled = index("payment", None, Some(0));
        settled.progress.reason = Some(Why::Settled.as_str().into());
        let mut given_up = index("cancel", None, None);
        given_up.progress.state = IndexState::NoData;
        let ids = progress.ids(&network).unwrap();

        use WatchAction::{Bump, Discard, Finish, Renew, Resend, Wait};
        for (case, indexes, height, expected) in [
            (
                "first final version wins",
                [
                    Some(index("payment", Some(1), None)),
                    Some(index("cancel", Some(1), None)),
                ],
                Some(1),
                Finish(Outcome::Final, None),
            ),
            (
                "a landed cancel ends as cancelled",
                [
                    Some(index("payment", None, None)),
                    Some(index("cancel", Some(1), None)),
                ],
                Some(1),
                Finish(Outcome::Cancelled, Some("cancelled")),
            ),
            (
                "discard before considering renewal or giving up",
                [Some(settled.clone()), Some(given_up)],
                Some(1),
                Discard(vec![ids[0].clone()]),
            ),
            (
                "missing current index",
                [Some(index("payment", None, None)), None],
                Some(1),
                Wait,
            ),
            (
                "node-only evidence prevents renewal",
                [Some(settled), None],
                Some(1),
                Finish(
                    Outcome::Expired,
                    Some("expired: not found only by a node's answer, not renewed"),
                ),
            ),
            (
                "renewal once no version is left",
                [Some(index("payment", None, Some(0))), None],
                Some(1),
                Renew(vec![ids[0].clone()]),
            ),
            (
                "unknown height",
                [
                    Some(index("payment", None, Some(0))),
                    Some(index("cancel", None, Some(0))),
                ],
                None,
                Resend,
            ),
            (
                "bump due",
                [
                    Some(index("payment", None, None)),
                    Some(index("cancel", None, None)),
                ],
                Some(1),
                Bump,
            ),
            (
                "earlier version found above finality",
                [
                    Some(index("payment", Some(2), None)),
                    Some(index("cancel", None, None)),
                ],
                Some(1),
                Wait,
            ),
        ] {
            let versions: Vec<_> = ids.iter().cloned().zip(indexes).collect();
            assert_eq!(
                decide_watch(&progress, tracking, &versions, height),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn a_refusal_names_its_reason_and_the_nodes_text() {
        let error = |reason: Option<Reason>| {
            let error = TransactionError::new(TransactionErrorKind::Rejected, "nonce too low");
            refused(&match reason {
                Some(reason) => error.with_reason(reason),
                None => error,
            })
        };
        assert_eq!(
            error(Some(Reason::NonceUsed)),
            "refused: nonce-used: nonce too low"
        );
        assert_eq!(
            error(Some(Reason::Other("code -32002".into()))),
            "refused: nonce too low"
        );
        assert_eq!(error(None), "refused: nonce too low");
    }
}
