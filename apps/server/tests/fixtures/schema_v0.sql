-- Original unversioned schema from 21c91f4. Keep fixed as init.sql evolves.

CREATE TABLE block (
    id              TEXT    NOT NULL PRIMARY KEY,
    chain           TEXT    NOT NULL,
    network         TEXT    NOT NULL,
    position        INTEGER NOT NULL, -- Native coordinate (height or slot).
    height          INTEGER NOT NULL, -- Produced-block count.
    hash            BLOB    NOT NULL,
    -- The parent block's id once it is stored: NULL for the first stored
    -- block of a run, set in the write that later stores the parent; NULL
    -- again once the parent is pruned.
    parent          TEXT    REFERENCES block (id) ON DELETE SET NULL,
    -- The parent as reported; the position is kept because the header is
    -- read back whole while `parent` is still NULL.
    parent_position INTEGER,          -- NULL exactly for genesis.
    parent_hash     BLOB,
    timestamp       INTEGER,          -- Unix seconds, when reported.
    CHECK (id = chain || '.' || network || '.' || lower(hex(hash))),
    CHECK ((parent_position IS NULL) = (parent_hash IS NULL)),
    CHECK (parent IS NULL
        OR parent = chain || '.' || network || '.' || lower(hex(parent_hash)))
);
CREATE UNIQUE INDEX block_position ON block (chain, network, position);
CREATE INDEX block_parent_hash ON block (chain, network, parent_hash)
    WHERE parent IS NULL;
CREATE INDEX block_parent ON block (parent);

CREATE TABLE "transaction" (
    id      TEXT    NOT NULL PRIMARY KEY,
    block   TEXT    REFERENCES block (id) ON DELETE CASCADE, -- NULL: pending, not mined.
    chain   TEXT    NOT NULL,
    network TEXT    NOT NULL,
    txid    TEXT    NOT NULL,          -- Chain-native id.
    "order" INTEGER,                   -- Position in the block.
    state   INTEGER NOT NULL,          -- 0 pending, 1 succeeded, 2 reverted.
    reason  TEXT,                      -- JSON Reason; reverted only.
    bytes   BLOB    NOT NULL,
    broadcasted_at INTEGER,            -- Unix ms this server recorded it, before its first broadcast; NULL: not ours.
    position INTEGER,                  -- Its block's; NULL while pending.
    CHECK (id = chain || '.' || network || '.' || txid),
    CHECK (state IN (0, 1, 2)),
    CHECK (state = 2 OR reason IS NULL)
);
CREATE INDEX transaction_block ON "transaction" (block);

CREATE TABLE leg (
    id            TEXT    NOT NULL PRIMARY KEY,
    block         TEXT    REFERENCES block (id) ON DELETE CASCADE, -- NULL: of a pending transaction, or an adjustment.
    "transaction" TEXT    REFERENCES "transaction" (id) ON DELETE CASCADE, -- NULL: a reward or an adjustment.
    leg_index     INTEGER NOT NULL, -- In its transaction, or the block's rewards; an adjustment's 0 or 1.
    kind          INTEGER NOT NULL, -- 0 received, 1 spent, 2 burned, 3 minted, 4 fee, 5 reward, 6 adjustment.
    address       TEXT    NOT NULL,
    asset         TEXT    NOT NULL,
    amount        TEXT    NOT NULL, -- Exact atomic decimal.
    coin_txid     TEXT,             -- The UTXO created (received) or consumed (spent).
    coin_index    INTEGER,
    wallet_index_id TEXT NOT NULL REFERENCES wallet_index (id) ON DELETE CASCADE,
    position      INTEGER,          -- The block's, or an adjustment's own; NULL while pending.
    seq           INTEGER,          -- Per index, never reused; NULL while pending.
    total         TEXT,             -- Exact decimal, signed; NULL while pending.
    total_received TEXT,            -- Exact decimal; NULL while pending.
    total_sent    TEXT,             -- Exact decimal; NULL while pending.
    archived_at   INTEGER,          -- A received coin: the jump line that wrote it off.
    -- Exact decimal USD, signed as the leg adds to its balance (negative
    -- for a spend, burn or fee): amount (in display units) times
    -- its asset's latest USD price when it was kept: the median close of
    -- the markets' newest hour of the asset (the market job's, in
    -- memory). NULL when there was none, and for a pending leg or an
    -- adjustment; never filled later.
    amount_usd    TEXT,
    -- As total_received and total_sent, in USD: each leg's amount_usd (none:
    -- 0) added. NULL while pending.
    total_received_usd TEXT,
    total_sent_usd TEXT,
    CHECK (kind BETWEEN 0 AND 6),
    CHECK (("transaction" IS NULL) = (kind IN (5, 6))),
    CHECK (kind <> 6 OR leg_index IN (0, 1)),
    CHECK ((coin_txid IS NULL) = (coin_index IS NULL)),
    CHECK (coin_txid IS NULL OR kind IN (0, 1)),
    CHECK (archived_at IS NULL OR (kind = 0 AND coin_txid IS NOT NULL)),
    CHECK (kind <> 6 OR block IS NULL),
    CHECK ((position IS NULL) = (total IS NULL)) -- Pending legs: neither.
);
CREATE INDEX leg_address ON leg (address, asset);
CREATE INDEX leg_wallet_index ON leg (wallet_index_id, position, seq);
CREATE UNIQUE INDEX leg_seq ON leg (wallet_index_id, seq);
CREATE INDEX leg_transaction ON leg ("transaction");
CREATE INDEX leg_block ON leg (block);
CREATE INDEX leg_coin ON leg (coin_txid, coin_index) WHERE coin_txid IS NOT NULL;

CREATE VIEW transaction_with_legs AS
SELECT
    t.*,
    COALESCE((
        SELECT json_group_array(
            json_object(
                'id', l.id,
                'block', l.block,
                'transaction', l."transaction",
                'leg_index', l.leg_index,
                'kind', l.kind,
                'address', l.address,
                'asset', l.asset,
                'amount', l.amount,
                'coin_txid', l.coin_txid,
                'coin_index', l.coin_index,
                'wallet_index_id', l.wallet_index_id,
                'position', l.position,
                'seq', l.seq,
                'total', l.total,
                'total_received', l.total_received,
                'total_sent', l.total_sent,
                'archived_at', l.archived_at,
                'amount_usd', l.amount_usd,
                'total_received_usd', l.total_received_usd,
                'total_sent_usd', l.total_sent_usd
            )
            ORDER BY l.leg_index
        )
        FROM leg l
        WHERE l."transaction" = t.id
    ), '[]') AS legs
FROM "transaction" t;

CREATE TABLE wallet (
    id      TEXT NOT NULL PRIMARY KEY,
    chain   TEXT NOT NULL,
    network TEXT NOT NULL,
    address TEXT NOT NULL,
    curve   TEXT,            -- NULL: watch-only (no key kept)
    secret  BLOB,            -- NULL: watch-only
    tags    TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(tags)),
    -- The caller's own reference (e.g. their customer id); not unique.
    external_id TEXT CHECK (external_id IS NULL OR length(external_id) BETWEEN 1 AND 128),
    CHECK (id = chain || '.' || network || '.' || address),
    CHECK ((curve IS NULL) = (secret IS NULL)),
    CHECK (curve IS NULL OR curve IN ('secp256k1', 'ed25519'))
);
CREATE INDEX wallet_network ON wallet (chain, network);
CREATE INDEX wallet_tags ON wallet (tags);

CREATE TABLE wallet_index (
    id             TEXT    NOT NULL PRIMARY KEY,
    wallet_id      TEXT    NOT NULL REFERENCES wallet (id) ON DELETE CASCADE,
    asset          TEXT    NOT NULL,
    requested_from INTEGER NOT NULL,
    birthday       INTEGER NOT NULL,
    indexed_at     INTEGER,
    state          INTEGER NOT NULL,
    reason         TEXT,
    CHECK (id = wallet_id || '.' || asset),
    CHECK (state IN (0, 1, 2))
);
CREATE INDEX wallet_index_wallet ON wallet_index (wallet_id);
CREATE INDEX wallet_index_progress ON wallet_index (indexed_at);

CREATE TABLE transaction_index (
    id             TEXT    NOT NULL PRIMARY KEY,
    chain          TEXT    NOT NULL,
    network        TEXT    NOT NULL,
    txid           TEXT    NOT NULL,
    broadcasted_at INTEGER NOT NULL,
    expires_height INTEGER,
    indexed_at     INTEGER,
    found_at       INTEGER,
    state          INTEGER NOT NULL,
    reason         TEXT,
    CHECK (id = chain || '.' || network || '.' || txid),
    CHECK (state IN (0, 1, 2))
);
CREATE INDEX transaction_index_network ON transaction_index (chain, network);
CREATE INDEX transaction_index_progress ON transaction_index (indexed_at);

CREATE VIEW wallet_index_with_balance AS
SELECT
    wi.*,
    w.chain,
    w.network,
    w.address,
    w.tags,
    w.secret IS NOT NULL AS keyed,
    wi.indexed_at AS indexed_through,
    MAX(i.tip - wi.indexed_at, 0) AS behind_tip,
    i.confirmed AS finality_at,
    IIF(i.confirmed IS NULL OR wi.indexed_at IS NULL, NULL, COALESCE(c.total, '0')) AS balance_confirmed,
    IIF(i.confirmed IS NULL OR wi.indexed_at IS NULL, NULL, COALESCE(c.total_received, '0')) AS balance_confirmed_received,
    IIF(i.confirmed IS NULL OR wi.indexed_at IS NULL, NULL, COALESCE(c.total_sent, '0')) AS balance_confirmed_sent,
    IIF(i.confirmed IS NULL OR wi.indexed_at IS NULL, NULL, COALESCE(c.total_received_usd, '0')) AS balance_confirmed_received_usd,
    IIF(i.confirmed IS NULL OR wi.indexed_at IS NULL, NULL, COALESCE(c.total_sent_usd, '0')) AS balance_confirmed_sent_usd,
    IIF(i.confirmed IS NULL OR wi.indexed_at IS NULL, NULL, (
        SELECT SUM_DECIMAL(v)
        FROM (
            SELECT COALESCE(c.total, '0') AS v
            UNION ALL
            -- Same as `block IS NULL` (CHECK); lets `leg_wallet_index` seek
            -- straight to the pending legs.
            SELECT '-' || p.amount
            FROM leg p
            WHERE p.wallet_index_id = wi.id
              AND p.position IS NULL
              AND p.kind IN (1, 2, 4)
            UNION ALL
            SELECT '-' || m.amount
            FROM leg m
            WHERE m.wallet_index_id = wi.id
              AND m.position > i.confirmed
              AND m.kind IN (1, 2, 4)
        )
    )) AS balance_confirmed_spendable,
    IIF(wi.indexed_at IS NULL, NULL, (
        SELECT SUM_DECIMAL(v)
        FROM (
            SELECT COALESCE(n.total, '0') AS v
            UNION ALL
            SELECT IIF(p.kind IN (1, 2, 4), '-' || p.amount, p.amount)
            FROM leg p
            WHERE p.wallet_index_id = wi.id
              AND p.position IS NULL
        )
    )) AS balance_pending
FROM wallet_index wi
JOIN wallet w ON w.id = wi.wallet_id
LEFT JOIN network_index i ON i.chain = w.chain
    AND i.network = w.network
LEFT JOIN leg c ON c.id = (
    SELECT l.id
    FROM leg l
    WHERE l.wallet_index_id = wi.id
      AND l.position <= i.confirmed
    ORDER BY l.position DESC, l.seq DESC
    LIMIT 1
)
LEFT JOIN leg n ON n.id = (
    SELECT l.id
    FROM leg l
    WHERE l.wallet_index_id = wi.id
      AND l.position IS NOT NULL
    ORDER BY l.position DESC, l.seq DESC
    LIMIT 1
);

CREATE TABLE network (
    chain                TEXT    NOT NULL,
    network              TEXT    NOT NULL,
    chain_id             TEXT,
    testnet              INTEGER NOT NULL,
    enabled              INTEGER NOT NULL,
    block_time_ms        INTEGER NOT NULL,
    confirmations        INTEGER NOT NULL,
    max_depth         INTEGER,
    explorer_address     TEXT,
    explorer_transaction TEXT,
    settings             TEXT    NOT NULL DEFAULT '{}',
    PRIMARY KEY (chain, network)
);

CREATE TABLE network_asset (
    chain            TEXT    NOT NULL,
    network          TEXT    NOT NULL,
    asset            TEXT    NOT NULL,
    kind             TEXT    NOT NULL,
    contract         TEXT,
    ticker           TEXT    NOT NULL,
    decimals         INTEGER NOT NULL,
    display_decimals INTEGER,
    PRIMARY KEY (chain, network, asset),
    FOREIGN KEY (chain, network) REFERENCES network (chain, network)
);

CREATE TABLE market (
    name       TEXT    PRIMARY KEY,
    feed       INTEGER NOT NULL DEFAULT 1 CHECK (feed IN (0, 1)),
    updated_at INTEGER NOT NULL
);

CREATE TABLE market_candle_1h (
    market     TEXT    NOT NULL REFERENCES market (name),
    asset      TEXT    NOT NULL,
    start      INTEGER NOT NULL,
    open       TEXT    NOT NULL,
    high       TEXT    NOT NULL,
    low        TEXT    NOT NULL,
    close      TEXT    NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (market, asset, start),
    CHECK (start % 3600 = 0)
);
CREATE INDEX market_candle_1h_start ON market_candle_1h (start, asset);

CREATE TABLE network_index (
    chain      TEXT    NOT NULL,
    network    TEXT    NOT NULL,
    tip        INTEGER NOT NULL,
    confirmed  INTEGER NOT NULL,
    indexed    INTEGER,
    checked_at INTEGER,
    blocks     INTEGER NOT NULL DEFAULT 0,
    reorgs     INTEGER NOT NULL DEFAULT 0,
    failures   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (chain, network),
    FOREIGN KEY (chain, network) REFERENCES network (chain, network)
);

CREATE TABLE network_endpoint (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    chain    TEXT    NOT NULL,
    network  TEXT    NOT NULL,
    url      TEXT    NOT NULL,
    position INTEGER NOT NULL,
    UNIQUE (chain, network, url),
    FOREIGN KEY (chain, network) REFERENCES network (chain, network)
);

CREATE TABLE network_endpoint_route (
    endpoint_id INTEGER NOT NULL REFERENCES network_endpoint (id) ON DELETE CASCADE,
    method      TEXT    NOT NULL,
    PRIMARY KEY (endpoint_id, method)
) WITHOUT ROWID;

CREATE TABLE network_endpoint_stats (
    endpoint_id  INTEGER PRIMARY KEY REFERENCES network_endpoint (id) ON DELETE CASCADE,
    calls        INTEGER NOT NULL,
    failed_calls INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
);

CREATE TRIGGER network_endpoint_stats_made AFTER INSERT ON network_endpoint
BEGIN
    INSERT OR IGNORE INTO network_endpoint_stats (endpoint_id, calls, failed_calls, updated_at)
    VALUES (NEW.id, 0, 0, CAST(strftime('%s', 'now') AS INTEGER) * 1000);
END;

CREATE TABLE network_endpoint_failure (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    endpoint_id INTEGER NOT NULL REFERENCES network_endpoint (id) ON DELETE CASCADE,
    at          INTEGER NOT NULL,
    kind        TEXT    NOT NULL,
    message     TEXT    NOT NULL
);
CREATE INDEX network_endpoint_failure_endpoint ON network_endpoint_failure (endpoint_id, id);

CREATE VIEW network_state AS
WITH
newest_failure AS (
    SELECT * FROM network_endpoint_failure
    WHERE id IN (SELECT MAX(id) FROM network_endpoint_failure GROUP BY endpoint_id)
),
endpoint AS (
    SELECT
        e.chain,
        e.network,
        e.id,
        e.url,
        e.position,
        s.calls,
        s.failed_calls,
        s.updated_at,
        CASE WHEN f.kind <> 'enabled' THEN json_object(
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
        chain,
        network,
        json_group_array(json_object(
            'id', id,
            'url', url,
            'position', position,
            'calls', calls,
            'failed_calls', failed_calls,
            'updated_at', updated_at,
            'disabled', json(disabled_by)
        ) ORDER BY position, id) AS endpoints
    FROM endpoint
    GROUP BY chain, network
),
assets AS (
    SELECT
        chain,
        network,
        json_group_array(json_object(
            'asset', asset,
            'kind', kind,
            'contract', contract,
            'ticker', ticker,
            'decimals', decimals,
            'display_decimals', display_decimals
        ) ORDER BY asset) AS assets
    FROM network_asset
    GROUP BY chain, network
),
route AS (
    SELECT
        e.chain,
        e.network,
        r.method,
        json_group_array(e.id ORDER BY e.position, e.id) AS endpoint_ids
    FROM network_endpoint_route r
    JOIN network_endpoint e ON e.id = r.endpoint_id
    GROUP BY e.chain, e.network, r.method
),
routes AS (
    SELECT
        chain,
        network,
        json_group_array(json_object(
            'method', method,
            'endpoint_ids', json(endpoint_ids)
        ) ORDER BY method) AS routes
    FROM route
    GROUP BY chain, network
),
index_job AS (
    SELECT topic, reason FROM q
    WHERE id IN (SELECT MAX(id) FROM q WHERE kind = 'index' GROUP BY topic)
)
SELECT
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
    COALESCE(a.assets, '[]') AS assets,
    COALESCE(r.routes, '[]') AS routes,
    CASE WHEN i.chain IS NOT NULL OR j.reason IS NOT NULL THEN json_object(
        'tip', i.tip,
        'confirmed', i.confirmed,
        'indexed', i.indexed,
        'checked_at', i.checked_at,
        'blocks', COALESCE(i.blocks, 0),
        'reorgs', COALESCE(i.reorgs, 0),
        'failures', COALESCE(i.failures, 0),
        'job_reason', j.reason
    ) END AS "index",
    COALESCE(e.endpoints, '[]') AS endpoints
FROM network n
LEFT JOIN network_index i ON i.chain = n.chain AND i.network = n.network
LEFT JOIN endpoints e ON e.chain = n.chain AND e.network = n.network
LEFT JOIN assets a ON a.chain = n.chain AND a.network = n.network
LEFT JOIN routes r ON r.chain = n.chain AND r.network = n.network
LEFT JOIN index_job j ON j.topic = 'index:' || n.chain || ':' || n.network;

CREATE TABLE log (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    at             INTEGER NOT NULL,
    level          TEXT    NOT NULL,
    target         TEXT    NOT NULL,
    message        TEXT,
    fields         TEXT    NOT NULL CHECK (json_valid(fields)),
    chain          TEXT,
    network        TEXT,
    job_id         INTEGER REFERENCES q (id) ON DELETE CASCADE,
    wallet_id      TEXT,
    transaction_id TEXT,
    trigger_id     TEXT,
    market         TEXT,
    CHECK ((chain IS NULL) = (network IS NULL)),
    FOREIGN KEY (chain, network) REFERENCES network (chain, network) ON DELETE CASCADE
);
CREATE INDEX log_network ON log (chain, network, id);
CREATE INDEX log_target ON log (target, id);
CREATE INDEX log_job ON log (job_id, id);
CREATE INDEX log_wallet ON log (wallet_id, id);
CREATE INDEX log_transaction ON log (transaction_id, id);
CREATE INDEX log_trigger ON log (trigger_id, id);
CREATE INDEX log_market ON log (market, id);
CREATE INDEX log_at ON log (at);

CREATE TABLE "trigger" (
    id         TEXT    NOT NULL PRIMARY KEY,
    chain      TEXT    NOT NULL,
    network    TEXT    NOT NULL,
    group_id   TEXT    NOT NULL, -- The batch it was created in: one UUIDv7 per create.
    selector   TEXT    NOT NULL CHECK (json_valid(selector)),
    filter     TEXT             CHECK (json_valid(filter)), -- NULL: no filter.
    "check"    TEXT    NOT NULL CHECK (json_valid("check")),
    action     TEXT    NOT NULL CHECK (json_valid(action)),
    enabled    INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL, -- Unix ms.
    updated_at INTEGER NOT NULL, -- Unix ms.
    -- Its latest run, set in the write that records it; NULL: never run.
    last_run   TEXT    REFERENCES trigger_run (id) ON DELETE SET NULL,
    -- JSON: what its last round saw (`trigger::LastRound`), acted or not;
    -- NULL: no round yet.
    last_round TEXT             CHECK (json_valid(last_round)),
    CHECK (length(id) BETWEEN 1 AND 64 AND id NOT GLOB '*[^a-z0-9-]*')
);
CREATE INDEX trigger_network ON "trigger" (chain, network);
CREATE INDEX trigger_group ON "trigger" (group_id);

CREATE TABLE trigger_run (
    id         TEXT    NOT NULL PRIMARY KEY,
    "trigger"  TEXT    NOT NULL REFERENCES "trigger" (id) ON DELETE CASCADE,
    started_at INTEGER NOT NULL, -- Unix ms.
    jobs       TEXT    NOT NULL CHECK (json_valid(jobs)), -- The send jobs' ids, a JSON list.
    stats      TEXT    NOT NULL CHECK (json_valid(stats)), -- JSON: what its round saw (`trigger::Stats`).
    CHECK (id = "trigger" || '.' || started_at)
);
CREATE INDEX trigger_run_latest ON trigger_run ("trigger", started_at);

CREATE TABLE q (
    id         INTEGER PRIMARY KEY AUTOINCREMENT, -- Identity and place in line.
    topic      TEXT    NOT NULL, -- What it locks: `a.b.c`; a prefix conflicts.
    kind       TEXT    NOT NULL, -- Worker selector.
    status     INTEGER NOT NULL, -- 0 pending, 1 running, 2 done, 3 failed, 4 skipped, 5 idle.
    run_at     INTEGER NOT NULL, -- ms since epoch; not started before; running: lease end.
    deadline   INTEGER,          -- ms since epoch; not started after.
    attempts   INTEGER NOT NULL, -- Executions started since it was last fresh.
    reason     TEXT,             -- Why it failed, or why it last retried.
    input      TEXT    NOT NULL, -- JSON: what to do; never changed.
    state      TEXT,             -- JSON: what the worker has done so far.
    created_at INTEGER NOT NULL, -- ms.
    updated_at INTEGER NOT NULL, -- ms; last written.
    CHECK (status IN (0, 1, 2, 3, 4, 5)),
    CHECK (attempts >= 0),
    CHECK (json_valid(input)),
    CHECK (state IS NULL OR json_valid(state))
);
CREATE INDEX q_unfinished ON q (topic) WHERE status IN (0, 1);
CREATE INDEX q_kind ON q (kind, topic) WHERE status IN (0, 1);
CREATE INDEX q_due ON q (kind, run_at) WHERE status IN (0, 1);

CREATE VIEW trigger_run_with_jobs AS
SELECT
    run.id AS run,
    run."trigger",
    run.started_at,
    run.stats,
    queued.key AS position,
    job.id AS job,
    job.status,
    job.reason
FROM trigger_run run
LEFT JOIN json_each(run.jobs) queued
LEFT JOIN q job ON job.id = CAST(queued.value AS INTEGER);

CREATE TABLE "user" (
    id             TEXT    PRIMARY KEY,         -- uuid v7; its client id is `user/{id}`.
    email          TEXT    NOT NULL UNIQUE,
    name           TEXT    NOT NULL,
    password_hash  TEXT,                        -- argon2id (PHC text); NULL: no dashboard login.
    scopes         TEXT    NOT NULL CHECK (json_valid(scopes)), -- JSON, `Scopes::pack` form.
    session_secret BLOB    NOT NULL,            -- 32 random bytes: signs the user's sessions (HS256).
    created_at     INTEGER NOT NULL,
    invalidated_at INTEGER,                     -- Every session issued at or before it: 401.
    disabled_at    INTEGER                      -- Disabled: every key and session refused.
);

CREATE TABLE user_key (
    id             TEXT    PRIMARY KEY,         -- `hip/…`: the key's public client id.
    user_id        TEXT    NOT NULL REFERENCES "user" (id) ON DELETE CASCADE,
    name           TEXT    NOT NULL,            -- "shop backend".
    secret_hash    BLOB    NOT NULL UNIQUE,     -- SHA-256 of `his/…`.
    secret         TEXT    NOT NULL,            -- `his/…`: the HS256 key of the key's sessions.
    scopes         TEXT    NOT NULL CHECK (json_valid(scopes)), -- JSON, packed; covered by the user's.
    created_at     INTEGER NOT NULL,
    expires_at     INTEGER,
    invalidated_at INTEGER,                     -- Every session it issued at or before it: 401.
    revoked_at     INTEGER,                     -- The key itself refused, its sessions too.
    last_used_at   INTEGER
);
CREATE INDEX user_key_user ON user_key (user_id);

CREATE TABLE user_2fa (
    user_id      TEXT    PRIMARY KEY REFERENCES "user" (id) ON DELETE CASCADE,
    secret       BLOB    NOT NULL,              -- The TOTP secret, kept plain.
    confirmed_at INTEGER,                       -- NULL until the first valid code.
    last_step    INTEGER,                       -- Step of the last code used: no replay.
    created_at   INTEGER NOT NULL
);

CREATE TABLE setting (
    key        TEXT    PRIMARY KEY,
    value      TEXT    NOT NULL,                -- JSON of the key's type.
    public     INTEGER NOT NULL,                -- 1: may be sent in any response, to anyone.
    updated_at INTEGER NOT NULL                 -- Unix ms.
);
