-- The hashinbox server's PostgreSQL schema and its starting rows. Applied once to an empty database, as one batch in
-- the caller's open transaction, into the first schema of `search_path`. No
-- migrations: a schema change means a fresh database.

-- The SDK schema: what `base`'s stores keep (BlockStore, TransactionStore,
-- InputStore, WalletStore, WalletIndexStore), in the one database. Applied
-- once to an empty database by the caller; no migrations.
--
-- A network is (chain, network). Positions and heights are BIGINT; amounts
-- are exact decimals (`monetary`: numeric), added in SQL by `SUM_DECIMAL`.
-- Text is `COLLATE "C"`: compared and ordered by its bytes.
-- JSON is kept as TEXT.
--
-- Blocks are kept up to the produced tip. A reorg deletes the blocks the
-- chain took back in one write (design 087): their facts go by cascade, this
-- server's own sent transactions go back to pending, and every index at or
-- above is capped below. Confirmation is a read (position <= the network's
-- `network_index` confirmed position). Below a network's line (on a chain
-- that reads balances its final block, else its tip less its `max_depth`),
-- the prune job deletes blocks that hold no facts (`block::db::prune`).
-- Nothing else names a block: an index's progress and an adjustment are
-- positions (design 087).
--
-- Mined facts (transactions and legs, rewards included) are kept only for
-- (address, asset) pairs with a wallet_index the block applies to
-- (BlockStore::insert).
-- A coin is a `received` leg with a coin; it is spent while a `spent` leg in
-- a block names it, so reorging the spending block unspends it.

-- Keys: every table's `id` is TEXT, its natural key joined with dots (dots
-- are URL-safe), and every foreign key references such an id. No part holds
-- a dot: chain and network slugs, lowercase hex hashes, chain address text,
-- asset ids and txids; the server refuses a part with a dot (or an empty one)
-- when it builds an id (`models::key`).

-- An exact amount.
CREATE DOMAIN monetary AS numeric;

-- The exact sum of amounts, nulls skipped; 0 over no row
-- (`dsql::sum_decimal`).
CREATE AGGREGATE SUM_DECIMAL(numeric)
    (SFUNC = numeric_add, STYPE = numeric, INITCOND = '0');

-- Whether two job topics may not run at once (`tasks::Topic::conflicts`): one
-- is the other, or a prefix of it at a dot. False when either is not a topic
-- (`tasks::Topic::parse`): empty, or with an empty segment.
CREATE FUNCTION CONFLICTS(a text, b text) RETURNS boolean
LANGUAGE sql IMMUTABLE
AS $$
    SELECT a <> '' AND left(a, 1) <> '.' AND right(a, 1) <> '.' AND strpos(a, '..') = 0
       AND b <> '' AND left(b, 1) <> '.' AND right(b, 1) <> '.' AND strpos(b, '..') = 0
       AND (a = b OR starts_with(a, b || '.') OR starts_with(b, a || '.'))
$$;

-- Whether job `id` (`status`, `run_at`, `attempts`) blocks job `job` at
-- `now`, their topics conflicting (`tasks::blocks`): it runs, or it is
-- pending ahead of `job` and due or retried.
CREATE FUNCTION BLOCKS(id bigint, status integer, run_at bigint, attempts integer, job bigint, now bigint)
RETURNS boolean
LANGUAGE sql IMMUTABLE
AS $$
    SELECT id <> job
       AND (status = 1 OR (status = 0 AND id < job AND (run_at <= now OR attempts > 0)))
$$;

-- An organization: the owner of everything below but the market's rows and
-- people. Its id is also its subdomain in the cloud and never changes; no id
-- is `market` or `prune`, the server's own queue topics, nor `none`, its own
-- rows in `?org=none`. Declared first so the tables below can reference `organization (id)`.
CREATE TABLE organization (
    id         TEXT COLLATE "C" NOT NULL PRIMARY KEY,
    name       TEXT COLLATE "C" NOT NULL,                 -- Shown; may change.
    created_at BIGINT           NOT NULL,                 -- Unix ms.
    CHECK (length(id) BETWEEN 1 AND 63 AND id ~ '^[a-z0-9]([a-z0-9-]*[a-z0-9])?$'),
    CHECK (id NOT IN ('www', 'api', 'admin', 'console', 'docs', 'mail', 'market', 'none', 'prune'))
);

-- id: "{chain}.{network}.{hash}". Kept again, it is not inserted twice.
CREATE TABLE block (
    org_id          TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    id              TEXT COLLATE "C" NOT NULL,
    chain           TEXT COLLATE "C" NOT NULL,
    network         TEXT COLLATE "C" NOT NULL,
    position        BIGINT  NOT NULL, -- Native coordinate (height or slot).
    height          BIGINT  NOT NULL, -- Produced-block count.
    hash            BYTEA   NOT NULL,
    -- The parent block's id once it is stored: NULL for the first stored
    -- block of a run, set in the write that later stores the parent; NULL
    -- again once the parent is pruned.
    parent          TEXT COLLATE "C",
    -- The parent as reported; the position is kept because the header is
    -- read back whole while `parent` is still NULL.
    parent_position BIGINT,           -- NULL exactly for genesis.
    parent_hash     BYTEA,
    timestamp       BIGINT,           -- Unix seconds, when reported.
    PRIMARY KEY (org_id, id),
    FOREIGN KEY (org_id, parent) REFERENCES block (org_id, id) ON DELETE SET NULL (parent),
    CHECK (id = chain || '.' || network || '.' || encode(hash, 'hex')),
    CHECK ((parent_position IS NULL) = (parent_hash IS NULL)),
    -- A parent with no `parent_hash` is refused.
    CHECK (parent IS NULL
        OR (parent_hash IS NOT NULL
            AND parent = chain || '.' || network || '.' || encode(parent_hash, 'hex')))
);
-- At most one block per position.
CREATE UNIQUE INDEX block_position ON block (org_id, chain, network, position);
CREATE INDEX block_parent_hash ON block (org_id, chain, network, parent_hash)
    WHERE parent IS NULL;
-- A block's kept children: what deleting it unlinks.
CREATE INDEX block_parent ON block (org_id, parent);

-- A transaction, once per txid of a network: pending (block NULL, kept by
-- TransactionStore::insert, a no-op when the txid is kept) or mined. Mining
-- (BlockStore::insert) upserts it: block, order, state, reason and bytes
-- become the mined ones and its legs are replaced by the mined legs;
-- `broadcasted_at` stays. This server's own sends are exactly the rows with
-- `broadcasted_at`. A reorg (design 087) deletes the others mined at or
-- above the position it takes back, their legs by cascade
-- (`transaction::db::delete_unbroadcast_from`), and sets ours there pending,
-- their legs too (`leg::db::set_pending_from`,
-- `transaction::db::set_pending_from`), before the blocks go: a reorg cannot
-- make funds appear, nor free what a send holds; its broadcast job owns it
-- until final, expired or forgotten. Nothing is left in a deleted block, so
-- its cascade never reaches a transaction.
-- id: "{chain}.{network}.{txid}".
CREATE TABLE "transaction" (
    org_id  TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    id      TEXT COLLATE "C" NOT NULL,
    block   TEXT COLLATE "C",          -- NULL: pending, not mined.
    chain   TEXT COLLATE "C" NOT NULL,
    network TEXT COLLATE "C" NOT NULL,
    txid    TEXT COLLATE "C" NOT NULL, -- Chain-native id.
    "order" BIGINT,                    -- Position in the block.
    state   INTEGER NOT NULL,          -- 0 pending, 1 succeeded, 2 reverted.
    reason  TEXT COLLATE "C",          -- JSON Reason; reverted only.
    bytes   BYTEA   NOT NULL,
    broadcasted_at BIGINT,             -- Unix ms this server recorded it, before its first broadcast; NULL: not ours.
    position BIGINT,                   -- Its block's; NULL while pending.
    PRIMARY KEY (org_id, id),
    FOREIGN KEY (org_id, block) REFERENCES block (org_id, id) ON DELETE CASCADE,
    CHECK (id = chain || '.' || network || '.' || txid),
    CHECK (state IN (0, 1, 2)),
    CHECK (state = 2 OR reason IS NULL)
);
CREATE INDEX transaction_block ON "transaction" (org_id, block);

-- One kept leg of a transaction, a block reward (value a block moved
-- with no transaction; signed), or an adjustment (design 083, signed, no
-- transaction and no block, only its position (design 087): leg 0, what
-- the chain's balance read says an index holds at a final position less its
-- total there (settle); leg 1, the coins a jump archived (write-off)); a
-- reorg's write deletes the adjustments at or above its position.
-- A coin a jump wrote off is archived (`archived_at`): never spendable
-- again. A pending transaction's legs have no block;
-- only legs of a block, and adjustments, count (balances, unspent
-- coins). Address and
-- asset are of the transaction's or block's network.
-- A mined leg is kept for the wallet index it applies to (and goes with
-- it), and carries its block's position, its `seq` and `total`: the
-- index's balance right after it, the previous mined leg's total plus
-- its signed amount (design 072), and `total_received` / `total_sent`:
-- what the chain showed come in (received, minted, reward) and go out
-- (spent, burned, fee) so far. An adjustment moves only `total`, so
-- `total = total_received - total_sent + the adjustments so far`. A spend
-- of a coin the index archived or never saw subtracts all the same: a
-- negative total means history is missing. `seq` is 1 + the highest the index has
-- ever kept (so never reused while kept, and unique: a second
-- writer of the same step is refused); within a block it follows
-- transaction order, then leg index, rewards after the transactions. An
-- index's legs order by (position, seq); its balance at a position is the
-- total of its last leg at or below it (none: 0). Written in that
-- order as blocks are kept, in one write transaction; a block kept again
-- (re-applied to an index) has its legs written again from the chain below
-- it. A pending leg has none of these: it is read by
-- address until mined. Deleting its block or its transaction deletes it.
-- id (built by `models/leg.rs`, not checked here): "{transaction}.{leg_index}",
-- "{block}.reward.{leg_index}", or
-- "{wallet_index_id}.adjustment.{position}.{leg_index}".
CREATE TABLE leg (
    org_id        TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    id            TEXT COLLATE "C" NOT NULL,
    block         TEXT COLLATE "C", -- NULL: of a pending transaction, or an adjustment.
    "transaction" TEXT COLLATE "C", -- NULL: a reward or an adjustment.
    leg_index     BIGINT  NOT NULL, -- In its transaction, or the block's rewards; an adjustment's 0 or 1.
    kind          INTEGER NOT NULL, -- 0 received, 1 spent, 2 burned, 3 minted, 4 fee, 5 reward, 6 adjustment.
    address       TEXT COLLATE "C" NOT NULL,
    asset         TEXT COLLATE "C" NOT NULL,
    amount        monetary NOT NULL, -- Exact atomic decimal.
    coin_txid     TEXT COLLATE "C", -- The UTXO created (received) or consumed (spent).
    coin_index    BIGINT,
    -- References wallet_index (org_id, id) ON DELETE CASCADE: added below it.
    wallet_index_id TEXT COLLATE "C" NOT NULL,
    position      BIGINT,           -- The block's, or an adjustment's own; NULL while pending.
    seq           BIGINT,           -- Per index, never reused; NULL while pending.
    total         monetary,         -- Exact decimal, signed; NULL while pending.
    total_received monetary,        -- Exact decimal; NULL while pending.
    total_sent    monetary,         -- Exact decimal; NULL while pending.
    archived_at   BIGINT,           -- A received coin: the jump line that wrote it off.
    -- Exact decimal USD, signed as the leg adds to its balance (negative
    -- for a spend, burn or fee): amount (in display units) times
    -- its asset's latest USD price when it was kept: the median close of
    -- the markets' newest hour of the asset (the market job's, in
    -- memory). NULL when there was none, and for a pending leg or an
    -- adjustment; never filled later.
    amount_usd    monetary,
    -- As total_received and total_sent, in USD: each leg's amount_usd (none:
    -- 0) added. NULL while pending.
    total_received_usd monetary,
    total_sent_usd monetary,
    PRIMARY KEY (org_id, id),
    FOREIGN KEY (org_id, block) REFERENCES block (org_id, id) ON DELETE CASCADE,
    FOREIGN KEY (org_id, "transaction") REFERENCES "transaction" (org_id, id) ON DELETE CASCADE,
    CHECK (kind BETWEEN 0 AND 6),
    CHECK (("transaction" IS NULL) = (kind IN (5, 6))),
    CHECK (kind <> 6 OR leg_index IN (0, 1)),
    CHECK ((coin_txid IS NULL) = (coin_index IS NULL)),
    CHECK (coin_txid IS NULL OR kind IN (0, 1)),
    CHECK (archived_at IS NULL OR (kind = 0 AND coin_txid IS NOT NULL)),
    CHECK (kind <> 6 OR block IS NULL),
    CHECK ((position IS NULL) = (total IS NULL)) -- Pending legs: neither.
);
CREATE INDEX leg_address ON leg (org_id, address, asset);
-- An index's last leg at or below a position: one seek.
CREATE INDEX leg_wallet_index ON leg (org_id, wallet_index_id, position, seq);
CREATE UNIQUE INDEX leg_seq ON leg (org_id, wallet_index_id, seq);
CREATE INDEX leg_transaction ON leg (org_id, "transaction");
-- A block's legs: what deleting it deletes.
CREATE INDEX leg_block ON leg (org_id, block);
CREATE INDEX leg_coin ON leg (org_id, coin_txid, coin_index) WHERE coin_txid IS NOT NULL;

-- A transaction with its legs (`legs`, JSON as the `Leg` model serializes them, by
-- leg_index; an amount is its plain decimal text): what every transaction
-- read answers.
CREATE VIEW transaction_with_legs AS
SELECT
    t.*,
    COALESCE((
        SELECT json_agg(
            json_build_object(
                'id', l.id,
                'block', l.block,
                'transaction', l."transaction",
                'leg_index', l.leg_index,
                'kind', l.kind,
                'address', l.address,
                'asset', l.asset,
                'amount', trim_scale(l.amount)::text,
                'coin_txid', l.coin_txid,
                'coin_index', l.coin_index,
                'wallet_index_id', l.wallet_index_id,
                'position', l.position,
                'seq', l.seq,
                'total', trim_scale(l.total)::text,
                'total_received', trim_scale(l.total_received)::text,
                'total_sent', trim_scale(l.total_sent)::text,
                'archived_at', l.archived_at,
                'amount_usd', trim_scale(l.amount_usd)::text,
                'total_received_usd', trim_scale(l.total_received_usd)::text,
                'total_sent_usd', trim_scale(l.total_sent_usd)::text
            )
            ORDER BY l.leg_index
        )::text
        FROM leg l
        WHERE l.org_id = t.org_id
          AND l."transaction" = t.id
    ), '[]') COLLATE "C" AS legs
FROM "transaction" t;

-- Every address the server knows on a network, keyed or watch-only: its
-- key's curve and bytes (both NULL: watch-only, no key kept), and its tags
-- (pipes' labels), a JSON list kept sorted, each once, each [a-z0-9-]{1,64}.
-- org_id: the organization it belongs to. Two organizations may each keep
-- the same address, each its own wallet, with its own indexes and legs.
-- id: "{chain}.{network}.{address}".
CREATE TABLE wallet (
    org_id  TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    id      TEXT COLLATE "C" NOT NULL,
    chain   TEXT COLLATE "C" NOT NULL,
    network TEXT COLLATE "C" NOT NULL,
    address TEXT COLLATE "C" NOT NULL,
    curve   TEXT COLLATE "C", -- NULL: watch-only (no key kept)
    secret  BYTEA,            -- NULL: watch-only
    tags    TEXT COLLATE "C" NOT NULL DEFAULT '[]' CHECK (tags IS JSON),
    -- The caller's own reference (e.g. their customer id); not unique.
    external_id TEXT COLLATE "C" CHECK (external_id IS NULL OR length(external_id) BETWEEN 1 AND 128),
    PRIMARY KEY (org_id, id),
    CHECK (id = chain || '.' || network || '.' || address),
    CHECK ((curve IS NULL) = (secret IS NULL)),
    CHECK (curve IS NULL OR curve IN ('secp256k1', 'ed25519'))
);
-- A key is one organization's: two spending one address would take each
-- other's nonces. Any number may watch it.
CREATE UNIQUE INDEX wallet_key ON wallet (id) WHERE secret IS NOT NULL;
-- A network's wallets (a reorg's, a round of triggers').
CREATE INDEX wallet_network ON wallet (org_id, chain, network);
-- No index on `tags`: a btree row holds
-- at most 2704 bytes, so a wallet with many tags would be refused.

-- One asset of one wallet being indexed; its chain, network and address are
-- the wallet's. Facts are kept for every block from birthday through
-- indexed_at, the position read through, with no gaps. NULL indexed_at:
-- nothing scanned yet.
-- requested_from: the start asked for; birthday moves past it, before the
-- first scan, to the first block the node serves.
-- state: 0 indexing, 1 paused, 2 no_data (the node no longer serves a block
-- it needs; reason says which). Only indexing indexes are scanned.
-- id: "{wallet_id}.{asset}".
CREATE TABLE wallet_index (
    org_id         TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    id             TEXT COLLATE "C" NOT NULL,
    wallet_id      TEXT COLLATE "C" NOT NULL,
    asset          TEXT COLLATE "C" NOT NULL,
    requested_from BIGINT  NOT NULL,
    birthday       BIGINT  NOT NULL,
    indexed_at     BIGINT,
    state          INTEGER NOT NULL,
    reason         TEXT COLLATE "C",
    PRIMARY KEY (org_id, id),
    FOREIGN KEY (org_id, wallet_id) REFERENCES wallet (org_id, id) ON DELETE CASCADE,
    CHECK (id = wallet_id || '.' || asset),
    CHECK (state IN (0, 1, 2))
);
CREATE INDEX wallet_index_wallet ON wallet_index (org_id, wallet_id);
CREATE INDEX wallet_index_progress ON wallet_index (org_id, indexed_at);
ALTER TABLE leg ADD FOREIGN KEY (org_id, wallet_index_id) REFERENCES wallet_index (org_id, id) ON DELETE CASCADE;

-- One sent transaction being looked for (design 085): the blocks from
-- `broadcasted_at` (the tip it was broadcast at) through `indexed_at` (a
-- position) are read for it, moved by every block kept as a wallet index
-- is, with no gaps; NULL indexed_at: nothing read yet. `found_at`: the
-- position it is mined in (NULL until mined), no longer read once set; a
-- reorg that takes it back clears it. Whether it reverted is its
-- transaction row's own state. `expires_height`: the last block height it
-- can land at (Solana's blockhash); NULL: never. state, only what the
-- index itself does: 0 indexing, 1 paused, 2 no_data (the node no longer
-- serves a block it needs, or it was given up: `reason`). The indexer
-- never judges expiry: one past its
-- `expires_height` reads on until its broadcast job drops it. Its
-- broadcast job deletes it once done.
-- id: the transaction's, "{chain}.{network}.{txid}".
CREATE TABLE transaction_index (
    org_id         TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    id             TEXT COLLATE "C" NOT NULL,
    chain          TEXT COLLATE "C" NOT NULL,
    network        TEXT COLLATE "C" NOT NULL,
    txid           TEXT COLLATE "C" NOT NULL,
    broadcasted_at BIGINT  NOT NULL,
    expires_height BIGINT,
    indexed_at     BIGINT,
    found_at       BIGINT,
    state          INTEGER NOT NULL,
    reason         TEXT COLLATE "C",
    PRIMARY KEY (org_id, id),
    CHECK (id = chain || '.' || network || '.' || txid),
    CHECK (state IN (0, 1, 2))
);
CREATE INDEX transaction_index_network ON transaction_index (org_id, chain, network);
CREATE INDEX transaction_index_progress ON transaction_index (org_id, indexed_at);


-- The hashinbox server's own tables.
--
-- Wallets are the SDK's `wallet` rows, their tags included; the server keeps
-- no wallet table of its own. It may read the SDK's tables; it writes only
-- its own, and a wallet's tags.

-- One row per network of an organization: what does not change while it
-- runs. `chain_id`, the chain's own id of it (Ethereum chain id, Solana
-- genesis hash; NULL where the name is enough). `block_time_ms`, the chain's
-- block (slot) time. `confirmations`, positions below the tip before a block
-- counts as confirmed. `max_depth`, how many positions below the tip a
-- wallet's start may be (NULL: no limit); at least `confirmations`; NULL on
-- a chain that reads balances (its line is its final block).
-- `explorer_address` / `explorer_transaction`, page URLs with `{address}` /
-- `{tx}` filled in (NULL: none). `settings`, the chain's own knobs as a JSON
-- object (fee limits, poll interval, ...); an absent key is the chain's
-- default. Seeded below.
CREATE TABLE network (
    org_id               TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    chain                TEXT COLLATE "C" NOT NULL,
    network              TEXT COLLATE "C" NOT NULL,
    chain_id             TEXT COLLATE "C",
    testnet              BOOLEAN NOT NULL,
    enabled              BOOLEAN NOT NULL,
    block_time_ms        BIGINT  NOT NULL,
    confirmations        BIGINT  NOT NULL,
    max_depth            BIGINT,
    explorer_address     TEXT COLLATE "C",
    explorer_transaction TEXT COLLATE "C",
    settings             TEXT COLLATE "C" NOT NULL DEFAULT '{}',
    PRIMARY KEY (org_id, chain, network)
);

-- Every asset of a network: its native currency (`kind` 'native', `asset`
-- 'native', no contract) and its tokens (`kind` 'contract', `asset` the
-- contract or mint). `display_decimals`: fractional digits a view shows
-- (NULL: all).
CREATE TABLE network_asset (
    org_id           TEXT COLLATE "C" NOT NULL,
    chain            TEXT COLLATE "C" NOT NULL,
    network          TEXT COLLATE "C" NOT NULL,
    asset            TEXT COLLATE "C" NOT NULL,
    kind             TEXT COLLATE "C" NOT NULL,
    contract         TEXT COLLATE "C",
    ticker           TEXT COLLATE "C" NOT NULL,
    decimals         BIGINT  NOT NULL,
    display_decimals BIGINT,
    PRIMARY KEY (org_id, chain, network, asset),
    FOREIGN KEY (org_id, chain, network) REFERENCES network (org_id, chain, network)
);

-- A source of market data, and later of swaps: one row per implementation
-- (`usecase::market`: binance, kraken, coinbase, bitstamp, coingecko),
-- seeded (below). feed: the market job asks it for quotes
-- (market_candle_1h); the user can turn one off. updated_at: Unix ms it was
-- last changed.
CREATE TABLE market (
    name       TEXT COLLATE "C" PRIMARY KEY,
    feed       BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at BIGINT  NOT NULL
);

-- One market's hour of one asset's USD price (the market job, asking
-- every 10 s): asset, a `network_asset` ticker (`BTC`); start, the hour,
-- Unix seconds, hour-aligned; open, high, low, close, exact decimal USD:
-- the hour's first quote, its extremes and its latest; updated_at, Unix ms
-- its last quote answered. What an asset was worth in an hour is the
-- median close of its candles. A USDT quote counts as USD 1:1 for a
-- non-stable asset; a stablecoin is quoted in USD only.
CREATE TABLE market_candle_1h (
    market     TEXT COLLATE "C" NOT NULL REFERENCES market (name),
    asset      TEXT COLLATE "C" NOT NULL,
    start      BIGINT   NOT NULL,
    open       monetary NOT NULL,
    high       monetary NOT NULL,
    low        monetary NOT NULL,
    close      monetary NOT NULL,
    updated_at BIGINT   NOT NULL,
    PRIMARY KEY (market, asset, start),
    CHECK (start % 3600 = 0)
);
-- Every market's candles of an hour (and asset): one seek.
CREATE INDEX market_candle_1h_start ON market_candle_1h (start, asset);

-- What each network's indexer last wrote, written the first time its tip is
-- known (no row: no tip yet; the server indexes every `enabled` network):
-- `tip`, the node's newest block; `confirmed`, `tip - confirmations`
-- (saturating), written with it; `indexed`, the last kept block (NULL: none
-- yet); `checked_at`, Unix ms of the last step whose tip moved. `blocks`
-- (kept), `reorgs` and `failures` count since the row was made. Why a step
-- failed is the index job's `q.reason`.
CREATE TABLE network_index (
    org_id     TEXT COLLATE "C" NOT NULL,
    chain      TEXT COLLATE "C" NOT NULL,
    network    TEXT COLLATE "C" NOT NULL,
    tip        BIGINT  NOT NULL,
    confirmed  BIGINT  NOT NULL,
    indexed    BIGINT,
    checked_at BIGINT,
    blocks     BIGINT  NOT NULL DEFAULT 0,
    reorgs     BIGINT  NOT NULL DEFAULT 0,
    failures   BIGINT  NOT NULL DEFAULT 0,
    PRIMARY KEY (org_id, chain, network),
    FOREIGN KEY (org_id, chain, network) REFERENCES network (org_id, chain, network)
);

-- A wallet index with its wallet's network, address, tags and organization, whether its
-- key is kept, the position it is indexed through and how far that is
-- behind its network's indexer tip, and the indexer's confirmed position
-- (`finality_at`). Its balances are NULL before its first block (NULL
-- `indexed_at`: a chain that reads balances has not settled it yet).
-- Its confirmed balances, NULL while that is unknown
-- (no `network_index` confirmed position): `balance_confirmed`,
-- `balance_confirmed_received`, `balance_confirmed_sent`, the totals of its
-- last mined leg at or below `finality_at` (`c`; 0: none), and
-- `balance_confirmed_received_usd`, `balance_confirmed_sent_usd`, that
-- leg's `total_received_usd` and `total_sent_usd`;
-- `balance_confirmed_spendable`, `balance_confirmed` less its outgoing legs
-- (spent, burned, fee) not yet in it: pending (no block), or mined in a
-- block above `finality_at`. `balance_pending`: what it will hold once
-- every pending transaction lands: the total of its newest mined leg,
-- any block (`n`; 0: none), with its pending legs (what this server sent,
-- not mined yet), in and out. Each
-- leg is one seek of `leg_wallet_index`.
-- Here, not above with `wallet_index`: it reads `network_index`, and a view's
-- tables must exist when it is made.
CREATE VIEW wallet_index_with_balance AS
SELECT
    wi.*,
    w.chain,
    w.network,
    w.address,
    w.tags,
    w.secret IS NOT NULL AS keyed,
    wi.indexed_at AS indexed_through,
    CASE WHEN i.tip - wi.indexed_at < 0 THEN 0 ELSE i.tip - wi.indexed_at END AS behind_tip,
    i.confirmed AS finality_at,
    CASE WHEN i.confirmed IS NULL OR wi.indexed_at IS NULL THEN NULL ELSE COALESCE(c.total, 0) END AS balance_confirmed,
    CASE WHEN i.confirmed IS NULL OR wi.indexed_at IS NULL THEN NULL ELSE COALESCE(c.total_received, 0) END AS balance_confirmed_received,
    CASE WHEN i.confirmed IS NULL OR wi.indexed_at IS NULL THEN NULL ELSE COALESCE(c.total_sent, 0) END AS balance_confirmed_sent,
    CASE WHEN i.confirmed IS NULL OR wi.indexed_at IS NULL THEN NULL ELSE COALESCE(c.total_received_usd, 0) END AS balance_confirmed_received_usd,
    CASE WHEN i.confirmed IS NULL OR wi.indexed_at IS NULL THEN NULL ELSE COALESCE(c.total_sent_usd, 0) END AS balance_confirmed_sent_usd,
    CASE WHEN i.confirmed IS NULL OR wi.indexed_at IS NULL THEN NULL ELSE (
        SELECT SUM_DECIMAL(v)
        FROM (
            SELECT COALESCE(c.total, 0) AS v
            UNION ALL
            -- Same as `block IS NULL` (CHECK); lets `leg_wallet_index` seek
            -- straight to the pending legs.
            SELECT -p.amount
            FROM leg p
            WHERE p.org_id = wi.org_id
              AND p.wallet_index_id = wi.id
              AND p.position IS NULL
              AND p.kind IN (1, 2, 4)
            UNION ALL
            SELECT -m.amount
            FROM leg m
            WHERE m.org_id = wi.org_id
              AND m.wallet_index_id = wi.id
              AND m.position > i.confirmed
              AND m.kind IN (1, 2, 4)
        ) AS movements
    ) END AS balance_confirmed_spendable,
    CASE WHEN wi.indexed_at IS NULL THEN NULL ELSE (
        SELECT SUM_DECIMAL(v)
        FROM (
            SELECT COALESCE(n.total, 0) AS v
            UNION ALL
            SELECT CASE WHEN p.kind IN (1, 2, 4) THEN -p.amount ELSE p.amount END
            FROM leg p
            WHERE p.org_id = wi.org_id
              AND p.wallet_index_id = wi.id
              AND p.position IS NULL
        ) AS movements
    ) END AS balance_pending
FROM wallet_index wi
JOIN wallet w ON w.org_id = wi.org_id
    AND w.id = wi.wallet_id
LEFT JOIN network_index i ON i.org_id = w.org_id
    AND i.chain = w.chain
    AND i.network = w.network
LEFT JOIN leg c ON c.org_id = wi.org_id AND c.id = (
    SELECT l.id
    FROM leg l
    WHERE l.org_id = wi.org_id
      AND l.wallet_index_id = wi.id
      AND l.position <= i.confirmed
    ORDER BY l.position DESC, l.seq DESC
    LIMIT 1
)
LEFT JOIN leg n ON n.org_id = wi.org_id AND n.id = (
    SELECT l.id
    FROM leg l
    WHERE l.org_id = wi.org_id
      AND l.wallet_index_id = wi.id
      AND l.position IS NOT NULL
    ORDER BY l.position DESC, l.seq DESC
    LIMIT 1
);

-- One RPC node of a network: its URL (keys, headers and `rpc.` settings
-- written in it), failing over by `position`, lowest first. Seeded below,
-- changed by verified edits. `id` is an integer, unlike the
-- natural TEXT keys above: a URL holds dots and secrets.
CREATE TABLE network_endpoint (
    id       BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    org_id   TEXT COLLATE "C" NOT NULL,
    chain    TEXT COLLATE "C" NOT NULL,
    network  TEXT COLLATE "C" NOT NULL,
    url      TEXT COLLATE "C" NOT NULL,
    position BIGINT  NOT NULL,
    UNIQUE (org_id, chain, network, url),
    FOREIGN KEY (org_id, chain, network) REFERENCES network (org_id, chain, network)
);

-- `rpc::Router` of a network: each method with rows here is spread round
-- robin over those endpoints; every other method goes to the cluster of all
-- the network's endpoints.
CREATE TABLE network_endpoint_route (
    endpoint_id BIGINT  NOT NULL REFERENCES network_endpoint (id) ON DELETE CASCADE,
    method      TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (endpoint_id, method)
);

-- One RPC node's counts, one row per `network_endpoint` row, made with it
-- (`network_endpoint_stats_made`): calls, failed_calls: its HTTP requests
-- since it was stored, and the failed ones, each written as it finishes;
-- updated_at: Unix ms of the last.
CREATE TABLE network_endpoint_stats (
    endpoint_id  BIGINT PRIMARY KEY REFERENCES network_endpoint (id) ON DELETE CASCADE,
    calls        BIGINT NOT NULL,
    failed_calls BIGINT NOT NULL,
    updated_at   BIGINT NOT NULL
);

-- Every stored node starts with its counts at zero.
CREATE FUNCTION network_endpoint_stats_made() RETURNS trigger
LANGUAGE plpgsql
AS $$
BEGIN
    INSERT INTO network_endpoint_stats (endpoint_id, calls, failed_calls, updated_at)
    VALUES (NEW.id, 0, 0, floor(extract(epoch FROM statement_timestamp()))::bigint * 1000)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END;
$$;
CREATE TRIGGER network_endpoint_stats_made AFTER INSERT ON network_endpoint
FOR EACH ROW EXECUTE FUNCTION network_endpoint_stats_made();

-- What disabled or enabled one RPC node, and why; its newest row is its
-- state: none or kind `enabled`, enabled; any other, disabled, `message`
-- why. kind: `http_401`, `http_403`, `http_404`, `rpc_401`, `rpc_403`,
-- `rpc_404` (a failure it cannot recover from), `wrong_chain` (it serves
-- another chain), `manual` (disabled by hand), `enabled` (enabled by hand).
-- at: Unix ms; message: why, never a URL. A failure it may recover from (a
-- rate limit, a timeout) is not here: it is in `log` (`rpc.http`).
CREATE TABLE network_endpoint_failure (
    id          BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    endpoint_id BIGINT  NOT NULL REFERENCES network_endpoint (id) ON DELETE CASCADE,
    at          BIGINT  NOT NULL,
    kind        TEXT COLLATE "C" NOT NULL,
    message     TEXT COLLATE "C" NOT NULL
);
-- A node's records, newest first: one seek.
CREATE INDEX network_endpoint_failure_endpoint ON network_endpoint_failure (endpoint_id, id);


-- One event the server kept (`usecase::logs::DbLayer`, `--log-db`): at: Unix
-- ms; level: error, warn, info, debug or trace; target: the event's code
-- (`rpc.http.failed`, `index.step`, ...); message: its own text, NULL for
-- its code's template (`apps/server/logs.json`); fields: its and its
-- spans' key=vals as a JSON object of text; chain, network: its network
-- (a `network` field), both NULL for one of no network; job_id: the job
-- it ran in (a `job_id` field), NULL outside a job, its logs deleted with
-- it; wallet_id,
-- transaction_id: the wallet (`{chain}.{network}.{address}`) and the
-- transaction (`{chain}.{network}.{txid}`) it concerns (a `wallet_id` or
-- `wallet` field, a `transaction_id` or `txid` field), NULL for none;
-- trigger_id: the trigger it concerns (a `trigger_id` or `trigger` field),
-- NULL for none; market: the market it concerns (a `market` field), NULL
-- for none; org_id: the organization its request or job ran in (an `org`
-- field), NULL for the server's own. No foreign key: an
-- entry never keeps a batch from being written, so what deletes an
-- organization deletes its entries with it (its id given again would read
-- them). Written in batches; the
-- prune job keeps debug and trace 24 hours, the rest 30 days, and at most
-- the newest 10 000 of each job, and outside a job of each network's of an
-- organization, of each organization's of no network and of the server's own.
CREATE TABLE log (
    id             BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    at             BIGINT  NOT NULL,
    level          TEXT COLLATE "C" NOT NULL,
    target         TEXT COLLATE "C" NOT NULL,
    message        TEXT COLLATE "C",
    fields         TEXT COLLATE "C" NOT NULL CHECK (fields IS JSON),
    chain          TEXT COLLATE "C",
    network        TEXT COLLATE "C",
    job_id         BIGINT, -- References q (id) ON DELETE CASCADE: added below it.
    wallet_id      TEXT COLLATE "C",
    transaction_id TEXT COLLATE "C",
    trigger_id     TEXT COLLATE "C",
    market         TEXT COLLATE "C",
    org_id         TEXT COLLATE "C",
    CHECK ((chain IS NULL) = (network IS NULL)),
    FOREIGN KEY (org_id, chain, network) REFERENCES network (org_id, chain, network) ON DELETE CASCADE
);
-- A network's entries, newest first: one seek.
CREATE INDEX log_network ON log (chain, network, id);
-- One event's entries, newest first.
CREATE INDEX log_target ON log (target, id);
-- A job's entries, newest first.
CREATE INDEX log_job ON log (job_id, id);
-- A wallet's entries, newest first.
CREATE INDEX log_wallet ON log (wallet_id, id);
-- A transaction's entries, newest first.
CREATE INDEX log_transaction ON log (transaction_id, id);
-- A trigger's entries, newest first.
CREATE INDEX log_trigger ON log (trigger_id, id);
-- A market's entries, newest first.
CREATE INDEX log_market ON log (market, id);
-- An organization's entries, newest first. The server's own (no
-- organization) are most of the log and never read by organization: left out.
CREATE INDEX log_org ON log (org_id, id) WHERE org_id IS NOT NULL;
-- Entries by time: a jump to a moment, and the prune.
CREATE INDEX log_at ON log (at);

-- One trigger (pipes) of one organization: its selector, filter, check and
-- action as JSON, the types of `apps/server/src/models/trigger.rs`. id: its
-- slug, chosen at creation, its organization's own: another may use it too.
CREATE TABLE "trigger" (
    org_id     TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    id         TEXT COLLATE "C" NOT NULL,
    chain      TEXT COLLATE "C" NOT NULL,
    network    TEXT COLLATE "C" NOT NULL,
    group_id   TEXT COLLATE "C" NOT NULL, -- The batch it was created in: one UUIDv7 per create.
    selector   TEXT COLLATE "C" NOT NULL CHECK (selector IS JSON),
    filter     TEXT COLLATE "C"          CHECK (filter IS JSON), -- NULL: no filter.
    "check"    TEXT COLLATE "C" NOT NULL CHECK ("check" IS JSON),
    action     TEXT COLLATE "C" NOT NULL CHECK (action IS JSON),
    enabled    BOOLEAN NOT NULL,
    created_at BIGINT  NOT NULL, -- Unix ms.
    updated_at BIGINT  NOT NULL, -- Unix ms.
    -- Its latest run, set in the write that records it; NULL: never run.
    -- References trigger_run (org_id, id): added below it. A run goes only
    -- with its trigger, never alone while it is the latest.
    last_run   TEXT COLLATE "C",
    -- JSON: what its last round saw (`trigger::LastRound`), acted or not;
    -- NULL: no round yet.
    last_round TEXT COLLATE "C"          CHECK (last_round IS JSON),
    PRIMARY KEY (org_id, id),
    CHECK (length(id) BETWEEN 1 AND 64 AND id !~ '[^a-z0-9-]')
);
CREATE INDEX trigger_network ON "trigger" (org_id, chain, network);
CREATE INDEX trigger_group ON "trigger" (group_id);

-- One run of a trigger: started when its action is decided, with the jobs
-- it queued.
-- id: "{trigger}.{started_at}": the same in every organization whose trigger
-- of that slug acted in the same round, so its organization is in its key.
CREATE TABLE trigger_run (
    org_id     TEXT COLLATE "C" NOT NULL,
    id         TEXT COLLATE "C" NOT NULL,
    "trigger"  TEXT COLLATE "C" NOT NULL,
    started_at BIGINT  NOT NULL, -- Unix ms.
    jobs       TEXT COLLATE "C" NOT NULL CHECK (jobs IS JSON), -- The send jobs' ids, a JSON list.
    stats      TEXT COLLATE "C" NOT NULL CHECK (stats IS JSON), -- JSON: what its round saw (`trigger::Stats`).
    PRIMARY KEY (org_id, id),
    FOREIGN KEY (org_id, "trigger") REFERENCES "trigger" (org_id, id) ON DELETE CASCADE,
    CHECK (id = "trigger" || '.' || started_at)
);
CREATE INDEX trigger_run_latest ON trigger_run (org_id, "trigger", started_at);
ALTER TABLE "trigger" ADD FOREIGN KEY (org_id, last_run) REFERENCES trigger_run (org_id, id);

-- Durable job queue (packages/tasks `Store`, the server's usecase/tasks.rs).

-- One row per job for its whole life; finished rows are the record. Queue
-- fields are the queue's; `input` and `state` are the job's worker's.
CREATE TABLE q (
    id         BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, -- Identity and place in line.
    org_id     TEXT COLLATE "C", -- The organization it works for, its input's; NULL: the server's own (market, prune).
    topic      TEXT COLLATE "C" NOT NULL, -- What it locks: `a.b.c`; a prefix conflicts.
    kind       TEXT COLLATE "C" NOT NULL, -- Worker selector.
    status     INTEGER NOT NULL, -- 0 pending, 1 running, 2 done, 3 failed, 4 skipped, 5 idle.
    run_at     BIGINT  NOT NULL, -- ms since epoch; not started before; running: lease end.
    deadline   BIGINT,           -- ms since epoch; not started after.
    attempts   INTEGER NOT NULL, -- Executions started since it was last fresh.
    reason     TEXT COLLATE "C", -- Why it failed, or why it last retried.
    input      TEXT COLLATE "C" NOT NULL, -- JSON: what to do; never changed.
    state      TEXT COLLATE "C", -- JSON: what the worker has done so far.
    created_at BIGINT  NOT NULL, -- ms.
    updated_at BIGINT  NOT NULL, -- ms; last written.
    CHECK (status IN (0, 1, 2, 3, 4, 5)),
    CHECK (attempts >= 0),
    CHECK (input IS JSON),
    CHECK (state IS NULL OR state IS JSON)
);
-- What a claim weighs a job against: the unfinished jobs, by topic.
CREATE INDEX q_unfinished ON q (topic) WHERE status IN (0, 1);
-- A kind's one unfinished job per topic.
CREATE INDEX q_kind ON q (kind, topic) WHERE status IN (0, 1);
-- An organization's jobs, last written first.
CREATE INDEX q_org ON q (org_id, updated_at, id);
-- A kind's due jobs.
CREATE INDEX q_due ON q (kind, run_at) WHERE status IN (0, 1);
ALTER TABLE log ADD FOREIGN KEY (job_id) REFERENCES q (id) ON DELETE CASCADE;

-- One network: its `network` row, and as JSON: `assets`, its
-- `network_asset` rows by asset; `routes`, its routed methods by method,
-- each one's endpoint ids in failover order; `index`, its `network_index`
-- row and `job_reason`, the reason of its newest index job (`q`, kind
-- `index`, topic `{org_id}.index:{chain}:{network}`), NULL when it has neither; and
-- `endpoints`, its nodes by position, each with its counts
-- (`network_endpoint_stats`) and `disabled`: its newest
-- `network_endpoint_failure` row unless that is an `enabled` one (NULL:
-- enabled). An empty list is `[]`.
-- Here, not above with `network_endpoint_failure`: it reads `q`, and a view's
-- tables must exist when it is made.
CREATE VIEW network_state AS
WITH
newest_failure AS (
    SELECT * FROM network_endpoint_failure
    WHERE id IN (SELECT MAX(id) FROM network_endpoint_failure GROUP BY endpoint_id)
),
endpoint AS (
    SELECT
        e.org_id,
        e.chain,
        e.network,
        e.id,
        e.url,
        e.position,
        s.calls,
        s.failed_calls,
        s.updated_at,
        CASE WHEN f.kind <> 'enabled' THEN json_build_object(
            'id', f.id,
            'endpoint_id', f.endpoint_id,
            'at', f.at,
            'kind', f.kind,
            'message', f.message
        ) END AS disabled_by
    FROM network_endpoint e
    JOIN network_endpoint_stats s ON s.endpoint_id = e.id
    LEFT JOIN newest_failure f ON f.endpoint_id = e.id
),
endpoints AS (
    SELECT
        org_id,
        chain,
        network,
        json_agg(json_build_object(
            'id', id,
            'url', url,
            'position', position,
            'calls', calls,
            'failed_calls', failed_calls,
            'updated_at', updated_at,
            'disabled', disabled_by
        ) ORDER BY position, id) AS endpoints
    FROM endpoint
    GROUP BY org_id, chain, network
),
assets AS (
    SELECT
        org_id,
        chain,
        network,
        json_agg(json_build_object(
            'asset', asset,
            'kind', kind,
            'contract', contract,
            'ticker', ticker,
            'decimals', decimals,
            'display_decimals', display_decimals
        ) ORDER BY asset) AS assets
    FROM network_asset
    GROUP BY org_id, chain, network
),
route AS (
    SELECT
        e.org_id,
        e.chain,
        e.network,
        r.method,
        json_agg(e.id ORDER BY e.position, e.id) AS endpoint_ids
    FROM network_endpoint_route r
    JOIN network_endpoint e ON e.id = r.endpoint_id
    GROUP BY e.org_id, e.chain, e.network, r.method
),
routes AS (
    SELECT
        org_id,
        chain,
        network,
        json_agg(json_build_object(
            'method', method,
            'endpoint_ids', endpoint_ids
        ) ORDER BY method) AS routes
    FROM route
    GROUP BY org_id, chain, network
),
index_job AS (
    SELECT topic, reason FROM q
    WHERE id IN (SELECT MAX(id) FROM q WHERE kind = 'index' GROUP BY topic)
)
SELECT
    n.org_id,
    n.chain,
    n.network,
    n.chain_id,
    n.testnet,
    n.enabled,
    n.block_time_ms,
    n.confirmations,
    n.max_depth,
    n.explorer_address,
    n.explorer_transaction,
    n.settings,
    COALESCE(a.assets::text, '[]') COLLATE "C" AS assets,
    COALESCE(r.routes::text, '[]') COLLATE "C" AS routes,
    CASE WHEN i.chain IS NOT NULL OR j.reason IS NOT NULL THEN json_build_object(
        'tip', i.tip,
        'confirmed', i.confirmed,
        'indexed', i.indexed,
        'checked_at', i.checked_at,
        'blocks', COALESCE(i.blocks, 0),
        'reorgs', COALESCE(i.reorgs, 0),
        'failures', COALESCE(i.failures, 0),
        'job_reason', j.reason
    )::text END COLLATE "C" AS "index",
    COALESCE(e.endpoints::text, '[]') COLLATE "C" AS endpoints
FROM network n
LEFT JOIN network_index i ON i.org_id = n.org_id AND i.chain = n.chain AND i.network = n.network
LEFT JOIN endpoints e ON e.org_id = n.org_id AND e.chain = n.chain AND e.network = n.network
LEFT JOIN assets a ON a.org_id = n.org_id AND a.chain = n.chain AND a.network = n.network
LEFT JOIN routes r ON r.org_id = n.org_id AND r.chain = n.chain AND r.network = n.network
LEFT JOIN index_job j ON j.topic = n.org_id || '.index:' || n.chain || ':' || n.network;

-- Each trigger run, with what its round saw (`stats`), and each send job it
-- queued, as the job is now: one row per job in the order queued
-- (`position`), its `job`, `status` and `reason` NULL when the job is no
-- longer kept; a run that queued none has one row of NULLs.
CREATE VIEW trigger_run_with_jobs AS
SELECT
    run.org_id,
    run.id AS run,
    run."trigger",
    run.started_at,
    run.stats,
    queued.key - 1 AS position,
    job.id AS job,
    job.status,
    job.reason
FROM trigger_run run
LEFT JOIN LATERAL json_array_elements_text(
    CASE WHEN json_typeof(run.jobs::json) = 'array' THEN run.jobs::json ELSE '[]'::json END
) WITH ORDINALITY AS queued (value, key) ON TRUE
LEFT JOIN q job ON job.id = CASE WHEN queued.value ~ '^[0-9]{1,18}$' THEN queued.value::bigint END;

-- A person (design 110): one login for every organization they are in. A
-- session is signed with `session_secret` and names no organization; its
-- `iat` is seconds, and one issued in the second of `invalidated_at` or
-- before is refused. A user still in an organization, and an organization
-- that still has a user, is not deleted. Times are Unix ms.
CREATE TABLE "user" (
    id             TEXT COLLATE "C" PRIMARY KEY,          -- uuid v7; its client id is `user/{id}`.
    email          TEXT COLLATE "C" NOT NULL UNIQUE,
    name           TEXT COLLATE "C" NOT NULL,
    password_hash  TEXT COLLATE "C",                      -- argon2id (PHC text); NULL: no password login.
    recovery_hash  TEXT COLLATE "C",                      -- argon2id of their 12 words; NULL: none made.
    scopes         TEXT COLLATE "C" NOT NULL DEFAULT '{}' CHECK (scopes IS JSON), -- Held everywhere; `Scopes::pack` form.
    session_secret BYTEA   NOT NULL                       -- 32 bytes: signs their sessions (HS256).
        DEFAULT decode(replace(gen_random_uuid()::text || gen_random_uuid()::text, '-', ''), 'hex'),
    invalidated_at BIGINT,                                -- Every session issued at or before it: 401.
    disabled_at    BIGINT,                                -- Every key and session refused, everywhere.
    created_at     BIGINT  NOT NULL
);

-- A user in one organization, and what they may do there besides their own
-- scopes (`com.hashinbox.org` or below).
CREATE TABLE organization_user (
    org_id         TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    user_id        TEXT COLLATE "C" NOT NULL REFERENCES "user" (id),
    scopes         TEXT COLLATE "C" NOT NULL CHECK (scopes IS JSON), -- Held here only; `Scopes::pack` form.
    disabled_at    BIGINT,                                -- Disabled here: as if not in it.
    created_at     BIGINT  NOT NULL,
    PRIMARY KEY (org_id, user_id)
);
-- A user's organizations.
CREATE INDEX organization_user_user ON organization_user (user_id);

-- A key a user issued in one organization: its public client id, its
-- secret (`his/…`, kept readable: it checks the HS256 sessions the key
-- signs) and the secret's hash. It goes with its user in that organization.
CREATE TABLE user_key (
    id             TEXT COLLATE "C" PRIMARY KEY,          -- `hip/…`: the key's public client id.
    org_id         TEXT COLLATE "C" NOT NULL,
    user_id        TEXT COLLATE "C" NOT NULL,
    name           TEXT COLLATE "C" NOT NULL,             -- "shop backend".
    secret_hash    BYTEA   NOT NULL UNIQUE,               -- SHA-256 of `his/…`.
    secret         TEXT COLLATE "C" NOT NULL,             -- `his/…`: the HS256 key of the key's sessions.
    scopes         TEXT COLLATE "C" NOT NULL CHECK (scopes IS JSON), -- JSON, packed; covered by the user's.
    created_at     BIGINT  NOT NULL,
    expires_at     BIGINT,
    invalidated_at BIGINT,                                -- Every session it issued at or before it: 401.
    revoked_at     BIGINT,                                -- The key itself refused, its sessions too.
    last_used_at   BIGINT,
    FOREIGN KEY (org_id, user_id) REFERENCES organization_user (org_id, user_id) ON DELETE CASCADE
);
CREATE INDEX user_key_user ON user_key (org_id, user_id, id);

-- A user's TOTP (RFC 6238), on once confirmed.
CREATE TABLE user_2fa (
    user_id      TEXT COLLATE "C" PRIMARY KEY REFERENCES "user" (id) ON DELETE CASCADE,
    secret       BYTEA   NOT NULL,                        -- The TOTP secret, kept plain.
    confirmed_at BIGINT,                                  -- NULL until the first valid code.
    last_step    BIGINT,                                  -- Step of the last code used: no replay.
    created_at   BIGINT  NOT NULL
);

-- An organization's settings (`models/setting.rs` declares every key): one
-- row per key written; a key with no row is its default. An organization
-- that still has a row cannot be deleted.
CREATE TABLE setting (
    org_id     TEXT COLLATE "C" NOT NULL REFERENCES organization (id),
    key        TEXT COLLATE "C" NOT NULL,
    value      TEXT COLLATE "C" NOT NULL,       -- JSON of the key's type.
    public     BOOLEAN NOT NULL,                -- TRUE: may be sent in any response, to anyone.
    updated_at BIGINT  NOT NULL,                -- Unix ms.
    PRIMARY KEY (org_id, key)
);


-- What the website shows of each organization (design 110): counts alone.
CREATE VIEW organization_stats AS
SELECT
    o.id AS org_id,
    (SELECT COUNT(*) FROM organization_user u WHERE u.org_id = o.id) AS users,
    (SELECT COUNT(*) FROM network n WHERE n.org_id = o.id) AS networks,
    (SELECT COUNT(*) FROM wallet w WHERE w.org_id = o.id) AS wallets,
    (SELECT COUNT(*) FROM "trigger" t WHERE t.org_id = o.id) AS triggers
FROM organization o;

-- The networks every organization starts with, made as its row is inserted:
-- their facts, assets and public endpoints. Whoever inserts the row needs no
-- right on these tables and makes nothing but these rows: the function runs
-- as its owner, on this schema's tables alone (its `search_path`, below).
-- Edit the rows to add, tune or disable a network; `settings` holds a
-- chain's own knobs (empty: every default). Ethereum fetches 10 blocks a
-- step (`batch`), which public nodes serve without rate-limiting. Ethereum
-- and Solana read balances: no `max_depth`; Ethereum's line is the block
-- after its confirmed one (64 confirmations: about two epochs, where
-- `finalized` sits), Solana's its tip less `read_depth` (a setting, default
-- 1000; at least `confirmations`). BNB Smart Chain (`bnb`) is Ethereum's
-- EVM under its own name: 0.45 s blocks, 15 confirmations (fast finality
-- finalizes within a few blocks), BEP-20 stablecoins at 18 decimals. Tron
-- reads no balance: it reads every block from a watch's start (no
-- `max_depth`: no limit), confirmed 19 below the tip (about its solidified
-- block), 10 blocks a step (two requests each). Bitcoin reads no balance
-- either: every block from a watch's start, confirmed 5 below the tip (6
-- deep), one block a step (with its inputs' coins a block is about 14 MB).
CREATE FUNCTION organization_networks_made() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER
AS $$
BEGIN
    INSERT INTO network (org_id, chain, network, chain_id, testnet, enabled, block_time_ms,
        confirmations, max_depth, explorer_address, explorer_transaction, settings)
    VALUES
        (NEW.id, 'ethereum', 'sepolia', '11155111', TRUE, TRUE, 12000, 64, NULL,
            'https://sepolia.etherscan.io/address/{address}',
            'https://sepolia.etherscan.io/tx/{tx}', '{"batch": 10}'),
        (NEW.id, 'ethereum', 'mainnet', '1', FALSE, TRUE, 12000, 64, NULL,
            'https://etherscan.io/address/{address}',
            'https://etherscan.io/tx/{tx}', '{"batch": 10}'),
        (NEW.id, 'bnb', 'testnet', '97', TRUE, TRUE, 450, 15, NULL,
            'https://testnet.bscscan.com/address/{address}',
            'https://testnet.bscscan.com/tx/{tx}', '{"batch": 10}'),
        (NEW.id, 'bnb', 'mainnet', '56', FALSE, TRUE, 450, 15, NULL,
            'https://bscscan.com/address/{address}',
            'https://bscscan.com/tx/{tx}', '{"batch": 10}'),
        (NEW.id, 'solana', 'devnet', 'EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG', TRUE, TRUE, 400, 32, NULL,
            'https://explorer.solana.com/address/{address}?cluster=devnet',
            'https://explorer.solana.com/tx/{tx}?cluster=devnet', '{"read_depth": 150}'),
        (NEW.id, 'solana', 'mainnet', '5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d', FALSE, TRUE, 400, 32, NULL,
            'https://explorer.solana.com/address/{address}',
            'https://explorer.solana.com/tx/{tx}', '{}'),
        (NEW.id, 'tron', 'nile', '0000000000000000d698d4192c56cb6be724a558448e2684802de4d6cd8690dc',
            TRUE, TRUE, 3000, 19, NULL,
            'https://nile.tronscan.org/#/address/{address}',
            'https://nile.tronscan.org/#/transaction/{tx}', '{"batch": 10}'),
        (NEW.id, 'tron', 'mainnet', '00000000000000001ebf88508a03865c71d452e25f4d51194196a1d22b6653dc',
            FALSE, TRUE, 3000, 19, NULL,
            'https://tronscan.org/#/address/{address}',
            'https://tronscan.org/#/transaction/{tx}', '{"batch": 10}'),
        (NEW.id, 'bitcoin', 'mainnet', NULL, FALSE, TRUE, 600000, 5, NULL,
            'https://mempool.space/address/{address}',
            'https://mempool.space/tx/{tx}', '{"batch": 1}');

    -- Circle's USDC (test USDC on the test networks), Tether's USDT; on BNB
    -- testnet, the BNB Chain faucet's USDT and USDC; on Nile, its test USDT. No
    -- USDC on Tron: Circle stopped minting it there in 2024 and ended its support.
    INSERT INTO network_asset (org_id, chain, network, asset, kind, contract, ticker, decimals,
        display_decimals)
    VALUES
        (NEW.id, 'ethereum', 'sepolia', 'native', 'native', NULL, 'ETH', 18, 12),
        (NEW.id, 'ethereum', 'sepolia', '0x1c7d4b196cb0c7b01d743fbc6116a902379c7238', 'contract',
            '0x1c7d4b196cb0c7b01d743fbc6116a902379c7238', 'USDC', 6, 2),
        (NEW.id, 'ethereum', 'mainnet', 'native', 'native', NULL, 'ETH', 18, 12),
        (NEW.id, 'ethereum', 'mainnet', '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48', 'contract',
            '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48', 'USDC', 6, 2),
        (NEW.id, 'ethereum', 'mainnet', '0xdac17f958d2ee523a2206206994597c13d831ec7', 'contract',
            '0xdac17f958d2ee523a2206206994597c13d831ec7', 'USDT', 6, 2),
        (NEW.id, 'bnb', 'testnet', 'native', 'native', NULL, 'BNB', 18, 8),
        (NEW.id, 'bnb', 'testnet', '0x337610d27c682e347c9cd60bd4b3b107c9d34ddd', 'contract',
            '0x337610d27c682e347c9cd60bd4b3b107c9d34ddd', 'USDT', 18, 2),
        (NEW.id, 'bnb', 'testnet', '0x64544969ed7ebf5f083679233325356ebe738930', 'contract',
            '0x64544969ed7ebf5f083679233325356ebe738930', 'USDC', 18, 2),
        (NEW.id, 'bnb', 'mainnet', 'native', 'native', NULL, 'BNB', 18, 8),
        (NEW.id, 'bnb', 'mainnet', '0x55d398326f99059ff775485246999027b3197955', 'contract',
            '0x55d398326f99059ff775485246999027b3197955', 'USDT', 18, 2),
        (NEW.id, 'bnb', 'mainnet', '0x8ac76a51cc950d9822d68b83fe1ad97b32cd580d', 'contract',
            '0x8ac76a51cc950d9822d68b83fe1ad97b32cd580d', 'USDC', 18, 2),
        (NEW.id, 'solana', 'devnet', 'native', 'native', NULL, 'SOL', 9, 4),
        (NEW.id, 'solana', 'devnet', '4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU', 'contract',
            '4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU', 'USDC', 6, 2),
        (NEW.id, 'solana', 'mainnet', 'native', 'native', NULL, 'SOL', 9, 4),
        (NEW.id, 'solana', 'mainnet', 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v', 'contract',
            'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v', 'USDC', 6, 2),
        (NEW.id, 'solana', 'mainnet', 'Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB', 'contract',
            'Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB', 'USDT', 6, 2),
        (NEW.id, 'tron', 'nile', 'native', 'native', NULL, 'TRX', 6, 4),
        (NEW.id, 'tron', 'nile', 'TXYZopYRdj2D9XRtbG411XZZ3kM5VkAeBf', 'contract',
            'TXYZopYRdj2D9XRtbG411XZZ3kM5VkAeBf', 'USDT', 6, 2),
        (NEW.id, 'tron', 'mainnet', 'native', 'native', NULL, 'TRX', 6, 4),
        (NEW.id, 'tron', 'mainnet', 'TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t', 'contract',
            'TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t', 'USDT', 6, 2),
        (NEW.id, 'bitcoin', 'mainnet', 'native', 'native', NULL, 'BTC', 8, 8);

    INSERT INTO network_endpoint (org_id, chain, network, url, position)
    VALUES
        (NEW.id, 'ethereum', 'sepolia', 'https://ethereum-sepolia-rpc.publicnode.com', 0),
        (NEW.id, 'ethereum', 'mainnet', 'https://ethereum-rpc.publicnode.com', 0),
        (NEW.id, 'bnb', 'testnet', 'https://bsc-testnet-rpc.publicnode.com', 0),
        (NEW.id, 'bnb', 'mainnet', 'https://bsc-rpc.publicnode.com', 0),
        (NEW.id, 'solana', 'devnet', 'https://api.devnet.solana.com', 0),
        (NEW.id, 'solana', 'mainnet', 'https://api.mainnet-beta.solana.com', 0),
        -- Tron's HTTP API. TronGrid without a key is rate-limited (HTTP 429
        -- past a few heavy calls a second): on mainnet it cannot keep up alone;
        -- add `?header.TRON-PRO-API-KEY=<key>` to its URL for real use.
        (NEW.id, 'tron', 'nile', 'https://nile.trongrid.io', 0),
        (NEW.id, 'tron', 'mainnet', 'https://tron-rpc.publicnode.com', 0),
        (NEW.id, 'tron', 'mainnet', 'https://api.trongrid.io', 1),
        -- Bitcoin Core's JSON-RPC, from a node that answers JSON-RPC 2.0 and
        -- serves a block with its inputs' coins (`getblock`, verbosity 3)
        -- without a key: publicnode.com's does neither.
        (NEW.id, 'bitcoin', 'mainnet', 'https://api.zan.top/public/btc-mainnet', 0);
    RETURN NULL;
END;
$$;
-- Its names are this schema's, a temporary table last: a caller's own
-- `network` neither takes the rows nor runs anything as the owner.
DO $$ BEGIN
    EXECUTE format(
        'ALTER FUNCTION %I.organization_networks_made() SET search_path = %I, pg_temp',
        current_schema(), current_schema());
END $$;
-- Its owner alone makes a trigger of it: no other role runs it on a table of
-- its own, to make these rows again for an organization that dropped them.
REVOKE ALL ON FUNCTION organization_networks_made() FROM PUBLIC;
CREATE TRIGGER organization_networks_made AFTER INSERT ON organization
FOR EACH ROW EXECUTE FUNCTION organization_networks_made();

-- The organization a new database starts with: a self-hosted install's only
-- one.
INSERT INTO organization (id, name, created_at)
VALUES ('default', 'default', 0);

-- Every market implementation, its price feed on.
INSERT INTO market (name, feed, updated_at)
VALUES
    ('binance', TRUE, 0),
    ('bitstamp', TRUE, 0),
    ('coinbase', TRUE, 0),
    ('coingecko', TRUE, 0),
    ('kraken', TRUE, 0);
