-- PostgreSQL twin of sqlite/0039_export_identity.sql (adr/0098). Storage
-- forms: 0001_init.sql.
CREATE TABLE export_identity (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    key_sealed BYTEA NOT NULL,
    created_at TEXT NOT NULL
);
