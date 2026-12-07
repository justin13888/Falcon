-- PostgreSQL twin of sqlite/0016_runtime_config.sql (adr/0046). Storage
-- forms: 0001_init.sql.
ALTER TABLE cameras ADD COLUMN settings_json TEXT;
ALTER TABLE cameras ADD COLUMN credentials_sealed BYTEA;
ALTER TABLE cameras ADD COLUMN config_revision BIGINT NOT NULL DEFAULT 1;

CREATE TABLE runtime_settings (
    id         BIGINT PRIMARY KEY CHECK (id = 1),
    document   TEXT NOT NULL,
    revision   BIGINT NOT NULL,
    updated_at TEXT COLLATE "C" NOT NULL
);
