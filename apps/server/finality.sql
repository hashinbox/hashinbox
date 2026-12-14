-- The last node-reported boundary. A depth estimate never creates a row.
-- Keeping it separately also works for databases with the original network_index.
CREATE TABLE IF NOT EXISTS network_reported_finality (
    chain    TEXT    NOT NULL,
    network  TEXT    NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY (chain, network),
    FOREIGN KEY (chain, network) REFERENCES network_index (chain, network)
        ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
);
