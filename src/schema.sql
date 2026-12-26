CREATE TABLE identities (platform BLOB NOT NULL, id_node BLOB NOT NULL,
    id BLOB NOT NULL UNIQUE, wallet BLOB NOT NULL, net BLOB NOT NULL,
    l1 BLOB NOT NULL, owed BLOB NOT NULL, surcharge BLOB NOT NULL,
    repay INTEGER NOT NULL, client_key TEXT, deadline INTEGER NOT NULL,
    step INTEGER NOT NULL DEFAULT 0, reserved BLOB NOT NULL, not_before INTEGER NOT NULL DEFAULT 0,
    retry_until INTEGER NOT NULL DEFAULT 0, waits INTEGER NOT NULL DEFAULT 0, done INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL, at INTEGER NOT NULL DEFAULT (unixepoch()), nonce INTEGER,
    hashes BLOB, signed_at INTEGER, pinned BLOB, worst BLOB, spent BLOB, refunded BLOB, loss BLOB,
    unpaid INTEGER, unattributed INTEGER, block INTEGER, block_hash BLOB, reverted INTEGER, failure TEXT,
    tx TEXT NOT NULL, send BLOB, cancel BLOB, detail BLOB, held_until INTEGER,
    PRIMARY KEY (platform, id_node, step),
    CHECK ((loss IS NULL) = (spent IS NULL) AND (loss IS NULL) = (refunded IS NULL)
        AND (loss IS NULL) = (unpaid IS NULL) AND (loss IS NULL) = (unattributed IS NULL)));
CREATE INDEX identities_status ON identities (status);
CREATE TABLE nonce (next INTEGER NOT NULL);
CREATE TABLE ledger (spent BLOB NOT NULL, repaid BLOB NOT NULL, debt BLOB NOT NULL);
INSERT INTO ledger (spent, repaid, debt) VALUES (zeroblob(32), zeroblob(32), zeroblob(32));
CREATE TABLE nodes (platform BLOB NOT NULL, id_node BLOB NOT NULL, debt BLOB NOT NULL,
    repays INTEGER NOT NULL DEFAULT 0, failed_repays INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (platform, id_node));
CREATE TABLE windows (client_key TEXT NOT NULL, dimension TEXT NOT NULL,
    window_secs INTEGER NOT NULL, window_start INTEGER NOT NULL, units INTEGER NOT NULL,
    PRIMARY KEY (client_key, dimension, window_secs, window_start));
CREATE TABLE counted (id BLOB NOT NULL, client_key TEXT NOT NULL, dimension TEXT NOT NULL,
    window_secs INTEGER NOT NULL, window_start INTEGER NOT NULL, units INTEGER NOT NULL);
CREATE INDEX counted_id ON counted (id);
CREATE TABLE ip_holds (id BLOB PRIMARY KEY, client_key TEXT NOT NULL,
    until INTEGER NOT NULL);
CREATE INDEX ip_holds_client ON ip_holds (client_key);
