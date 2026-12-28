-- PostgreSQL twin of sqlite/0037_push_identity.sql (adr/0094).
CREATE TABLE push_identity (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    key_sealed BYTEA NOT NULL,
    created_at TEXT NOT NULL
);
