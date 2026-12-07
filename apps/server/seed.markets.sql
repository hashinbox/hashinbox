-- Shared by both backends; each implemented market starts with its feed on.
INSERT INTO market (name, feed, updated_at)
VALUES
    ('binance', TRUE, 0),
    ('bitstamp', TRUE, 0),
    ('coinbase', TRUE, 0),
    ('coingecko', TRUE, 0),
    ('kraken', TRUE, 0);
