# 106: The broadcast job, split: a job that decides, a payment usecase that works

Status: proposed; the watch decision is built in place (`decide_watch` → `WatchAction`, where
the first draft had `Watched::of`). Behaviour stays the same. Refactor of
`apps/server/src/usecase/workers/broadcast.rs`; the states are 084's Resolution.

## Today

One file with `Broadcast { container, db }`.

| Piece | What it does | Touches |
|---|---|---|
| `SendIntent` | the job's input; `sender()`, `asset()` | - |
| `build` | `sign`, `index`, then `record` the pending row + index + job state | SDK, node, DB write |
| `keyed` | the network's factory and the sender's kept signer | DB read |
| `sign` / `replacement` | build and sign the payment, a bump, a cancel, a renewal | SDK, node |
| `index` | the transaction index from the tip now | SDK, node |
| `record` | one `dsql::begin`: the caller's write + `task::db::update`; then `task.save` | DB write, the job |
| `send` / `resend` | read the kept row, broadcast it, read the node's answer (`Sent`) | DB read, node |
| `watch` | read every version's index and the confirmed height, then choose a `WatchAction` | DB read, pure |
| `bump` | loop sign → `replace` write → send → `restore` write on refusal (`Bumped`) | SDK, node, 2 DB writes |
| `discard` / `renew` | drop expired versions; sign a new one and record it | SDK, DB write |
| `end` | delete every version's rows and indexes, store the outcome, log `send.end.*` | DB write |
| `run` / `cut` / `payment` | timeout, Retry→Again, the state machine, every log line | everything |

- Job state is `Progress` (`models/task_job.rs`): no state → new; `sent: false` → recorded;
  `sent: true` → sent; `outcome` set → ended.
- Why it is hard to read:
  - `payment` mixes deciding, calling, logging (about 40 lines of `match` per
    event) and Ack mapping.
  - Every step takes `&mut Context`, so the payment work cannot be read or tested
    without the queue.
  - `Progress` is rebuilt by hand in four struct literals (`build`, `bump`, `renew`,
    `end`); each knows the bump/cancel bookkeeping.
  - `bump` is one function across SDK, two writes and a node call, with a loop that
    falls from bump to cancel.
  - DB reads (`keyed`, `kept`, `watch`) sit beside node calls in the same struct; the
    connection rule holds, but only by care.

## Proposal

Two parts. The job owns the queue (`Context`, `Ack`, the job's state). The payment usecase
owns the transaction (SDK, node, rows). The payment usecase never sees `tasks::Context`.

### (a) The job: `usecase/workers/broadcast.rs`

- `Broadcast { payments: Payments }`, the `Worker` impl (`KIND`, `POLICY`, `topic`), `run`,
  `cut`, `next_check`: unchanged.
- `step(task) -> Ack`: reads `Progress`, picks the step, calls it, maps the result to an
  `Ack`, saves the new `Progress` on `task`. Nothing else.
- `decide_watch(progress, tracking, versions, height) -> WatchAction`: the next step from one
  snapshot of the versions, by the first rule that holds. Pure. Built.
- `saved(task, written) -> Result<Progress, Ack>`: after every payment write, puts the
  committed `Progress` on `task` (`task.save`), so a run cut later never stores a stale state.
- The bump is three calls in the job (`replace`, `send`, `restore`). Each write is saved
  before the next call.

### (b) The payment usecase: `usecase/payments/`

| File | Type / fn | One job | Touches |
|---|---|---|---|
| `mod.rs` | `Payments { container, db }`, `tracking`, `has_node` | the handle the job holds | - |
| `mod.rs` | `SendIntent` (moved), `SendIntent::new`, `transfer()` | the input; amount and recipient parsed once | - |
| `mod.rs` | `Stop { Retry, Fail }` | why signing cannot go on | - |
| `sign.rs` | `sign(intent) -> Result<Signed, Stop>` | first version: signer, builder, sign, index | DB read (signer), SDK, node |
| `sign.rs` | `next(intent, state, Next) -> Result<Signed, TransactionError>` | the next version: `Next::Payment` (bump, renewal) or `Next::Cancel` | DB read (signer), SDK, node |
| `sign.rs` | `Signed { transaction, builder, index }` | a signed version, its builder state, its index | - |
| `write.rs` | `record`, `replace`, `restore`, `discard`, `renew`, `end` | one DB transaction each, the job state included | DB write |
| `send.rs` | `send(network, txid) -> Sent`, `resend(network, txid) -> bool` | broadcast the kept bytes, read the node's answer | DB read, node |
| `send.rs` | `refused(error)` (+ its test) | a refusal as the job's reason | - |
| `watch.rs` | `watch(network, progress)` | one snapshot: every version's index and the confirmed height | DB read |

- The outcome enums stay as they are: `Sent`, `Bumped` (now built by the job
  from three calls). Each gets a `log(&self, txid)` that emits its own event, so the job
  logs with one line per step.
- `models/task_job.rs`, `Progress` transitions, build only:
  - `Progress::new(txid, builder)`, `sent()`, `replaced_by(txid, builder, Next)`,
    `renewed(txid, builder)`, `restored(bumps)`, `ended(outcome, reason)`.
  - These replace the four struct literals.
- `models/task_job.rs`, `db::save_progress(tx, job, progress)`: `task::db::update` plus the
  "the run has ended" check. Today this lives inside `record`.
- `usecase/indexes/transaction.rs` adds `delete_versions` (today's `delete`) and
  `find_versions` (watch's read), as 090 already planned.
- Renames from 090: `index` → `sign::watch_index`, `kept` → `send::find_transaction`.

## The job's core

```
step(task):
  if !payments.has_node(network): return again(NO_ENABLED_ENDPOINT)
  progress = match task.state():
    None    => match payments.sign(intent) then payments.record(job, Progress::new(..), signed):
                 Ok(p)   => saved(task, p)               // falls through to send
                 Retry   => return Retry(why)
                 Fail    => return Fail(why)             // refused funds: Fail too
    Some(p) => p
  if !progress.sent:
    match payments.send(network, txid):
      Accepted | Mined => saved(progress.sent()); again(None)
      Unsure(why)      => saved(progress.sent()); again(why)
      Refused(why)     => end(Refused, Fail(why))
      Forgotten        => end(Forgotten, Fail("forgotten"))
  match decide_watch(progress, tracking, payments.watch(network, progress)):
    Finish(outcome, None)          => end(outcome, Done)
    Finish(outcome, why)           => end(outcome, Fail(why))
    Discard(versions)              => payments.discard(..); again
    Renew(versions)                => payments.next + payments.renew; Again(now)
    Wait                           => again(None)
    Resend                         => payments.resend: kept → again; gone → end(Forgotten)
    Bump                           => bump(task); again(why)
    Err(e)                         => again(e)

bump(task):
  signed = payments.next(Payment), else payments.next(Cancel); none → resend, "stuck: …"
  saved(payments.replace(job, progress.replaced_by(..), old, signed))   // refused funds: as Cancel
  match payments.send(network, new txid):
    Refused(why) => saved(payments.restore(job, progress.restored(bumps), old, new)); why
    other        => other's why
```

- `end(outcome, ack)` = `payments.end(job, progress.ended(outcome, ack's reason))`, saved,
  then `ack`; refused → `Retry`.
- `run` keeps the cut at `RUN` and maps `Retry` to `Again(next_check)` once a state exists.

## DB and node boundaries

- Only `write.rs` opens a write (`dsql::begin`). It never calls the container. Each write
  takes a connection, commits, and drops it before it returns.
- `sign.rs` and the node half of `send.rs` take no connection. Short reads happen before the
  node call, each through `dsql::with_conn`: the signer (`keyed`) and the kept row
  (`find_transaction`).
- `watch.rs` reads one snapshot (`dsql::read`): every version's index and the confirmed
  height. Then the job decides with no connection held.
- The job holds no connection. Its only store write is `task.save` (through `tasks::Store`).
- One transaction each, every one with `save_progress` inside:
  - `record`: funds check, pending row, legs, index.
  - `replace`: old forgotten (`replaced`), new recorded, its index.
  - `restore`: new forgotten (`refused`), its index deleted, old pending again.
  - `discard`: the expired versions' rows, legs, indexes.
  - `renew`: expired dropped, new recorded, its index.
  - `end`: every version's pending rows, legs, indexes.
- A broadcast is never inside a transaction: record first, send after (084).

## What stays the same

- Behaviour: every state, every move and every terminal outcome of 084's Resolution. The
  bump-to-cancel fallback and the "stuck" resend too.
- Job state JSON: `Progress` and `Outcome` serde untouched. Queued and running jobs read
  as before.
- Policy: `KIND`, topic `chain:network.address`, concurrency 4, `TIMEOUT`, the `RUN` cut,
  Retry→Again once recorded, `next_check`.
- Events and spans: the same targets (`send.sign.*`, `send.broadcast.*`, `send.bump`,
  `send.cancel`, `send.end.*`), fields, levels and span names. Reasons word for word.
- Enqueue side: `usecase/wallets.rs::send` and the trigger actions build `SendIntent` as
  before (through `SendIntent::new` once it exists).

## Verified by

- The existing tests, unchanged except imports: `tests/send.rs`, `tests/check.rs`,
  `tests/events.rs`, `tests/pipe.rs`, `tests/cases/{bumped,lost,watched,split,duplicate}.rs`.
- `refused`'s unit test moves with it. One new pure test for `decide_watch` (landed,
  expired: discard/settled/renew, bump due, missing), with no database.
- `cargo fmt`, `cargo clippy`, `cargo test -p server`; `scripts/server-layers.py` (the
  payment usecase imports no worker).
- A grep of event targets and reason strings, before and after: same set.

## Order (each step green)

1. `Progress` transitions and `save_progress` in `models/task_job.rs`. The worker uses them.
2. `usecase/payments/{send,watch}.rs`, plus `find_versions` and `delete_versions`. Pure
   moves.
3. `usecase/payments/{sign,write}.rs`. `record` loses `&mut Context`.
4. The job rewritten as `step`. The bump becomes three calls. `SendIntent` moves.

## Open questions

1. Name: `usecase/payments/` (the payment), `usecase/send/`, or `usecase/broadcasts/`?
2. Where `SendIntent` lives: `usecase/payments` (proposed; api and trigger import it from
   there), or `models/` (a stored JSON shape, but no table)?
3. `Progress` shape: keep `sent: bool` now (proposed), or take 090's
   `stage: Recorded | Sent | Ended(Outcome)` in the same change, serde-compatible?
4. The bump: three calls in the job (proposed; each write saved), or one `payments::bump`
   that takes a save callback?
5. Events: `log` on the outcome enums (proposed), or every log line in the job?
6. `Payments` as a struct holding `container` + `db`, or free functions taking both?
