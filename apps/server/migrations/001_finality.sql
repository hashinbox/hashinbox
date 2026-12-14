-- Existing confirmed heights are depth estimates. No block hash was recorded.
ALTER TABLE network_index ADD COLUMN reported INTEGER NOT NULL DEFAULT 0;

CREATE TABLE network_finality (
    chain    TEXT    NOT NULL,
    network  TEXT    NOT NULL,
    position INTEGER NOT NULL,
    hash     BLOB    NOT NULL,
    PRIMARY KEY (chain, network),
    FOREIGN KEY (chain, network) REFERENCES network (chain, network)
);
