-- The initial PG slice: settings and the market catalogue only.
-- This is not yet the schema required to serve the complete application.

CREATE TABLE market (
    name       TEXT COLLATE "C" PRIMARY KEY,
    feed       BOOLEAN NOT NULL DEFAULT TRUE,
    updated_at BIGINT NOT NULL
);

CREATE TABLE setting (
    key        TEXT COLLATE "C" PRIMARY KEY,
    value      TEXT NOT NULL,
    public     BOOLEAN NOT NULL,
    updated_at BIGINT NOT NULL
);
