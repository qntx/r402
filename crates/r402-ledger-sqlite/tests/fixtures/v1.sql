-- A schema version 1 ledger file as r402-ledger-sqlite 1.0.0-alpha.0 writes it.
CREATE TABLE settlements (
    key       TEXT    NOT NULL PRIMARY KEY,
    holder    INTEGER NOT NULL,
    reconcile INTEGER NOT NULL,
    claimant  TEXT,
    state     INTEGER NOT NULL,
    tx        TEXT,
    payer     TEXT,
    outcome   TEXT,
    expires   INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX settlements_by_expiry ON settlements (expires);
CREATE TABLE ledger (
    id         INTEGER NOT NULL PRIMARY KEY CHECK (id = 0),
    next_token INTEGER NOT NULL,
    rows       INTEGER NOT NULL
) STRICT;
INSERT INTO ledger (id, next_token, rows) VALUES (0, 8, 4);
INSERT INTO settlements (key, holder, reconcile, claimant, state, tx, payer, outcome, expires) VALUES
    ('golden/reserved', 0, 1, 'A', 0, NULL, NULL, NULL, 1700000060000000000),
    ('golden/pending', 2, 3, NULL, 1, '0xpending', '0xpayer', NULL, 1700000120000000000),
    ('golden/confirmed', 4, 5, 'request-1', 2, '0xconfirmed', '0xpayer', '{"v":1,"result":"confirmed","amount":"1000"}', 1700000300000000000),
    ('golden/failed', 6, 7, NULL, 2, '0xfailed', NULL, '{"v":1,"result":"failed","code":"invalid_transaction_state","message":"execution reverted","payer":"0xpayer"}', 1700000300000000000);
PRAGMA user_version = 1;
