-- PostgreSQL twin of sqlite/0018_data_keys.sql (adr/0049). Storage forms:
-- 0001_init.sql.
CREATE TABLE data_keys (
    id         TEXT PRIMARY KEY,
    scope      TEXT NOT NULL,
    day        TEXT COLLATE "C" NOT NULL,
    kek_id     TEXT NOT NULL,
    wrapped    BYTEA NOT NULL,
    created_at TEXT COLLATE "C" NOT NULL,
    UNIQUE (scope, day)
);

CREATE INDEX idx_data_keys_kek ON data_keys(kek_id);
