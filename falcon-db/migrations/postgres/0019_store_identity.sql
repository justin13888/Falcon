-- PostgreSQL twin of sqlite/0019_store_identity.sql (adr/0060). Storage
-- forms: 0001_init.sql.
CREATE TABLE database_identity (
    id   BIGINT PRIMARY KEY CHECK (id = 1),
    uuid TEXT NOT NULL
);

CREATE TABLE stores (
    id            TEXT PRIMARY KEY,
    location      TEXT NOT NULL UNIQUE,
    open_sequence BIGINT,
    open_id       TEXT,
    opened_at     TEXT COLLATE "C",
    claim_id      TEXT,
    claimed_at    TEXT COLLATE "C",
    created_at    TEXT COLLATE "C" NOT NULL
);
