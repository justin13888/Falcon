-- PostgreSQL twin of sqlite/0020_replication_outbox.sql (adr/0063). Storage
-- forms: 0001_init.sql.
CREATE TABLE replication_targets (
    target     TEXT PRIMARY KEY,
    store_id   TEXT,
    created_at TEXT COLLATE "C" NOT NULL
);

CREATE TABLE replication_tasks (
    target          TEXT NOT NULL,
    storage_key     TEXT NOT NULL,
    op              TEXT NOT NULL CHECK (op IN ('copy', 'delete')),
    backfill        BOOLEAN NOT NULL DEFAULT FALSE,
    queued_at       TEXT COLLATE "C" NOT NULL,
    next_attempt_at TEXT COLLATE "C" NOT NULL,
    attempts        BIGINT NOT NULL DEFAULT 0,
    version         BIGINT NOT NULL DEFAULT 1,
    last_error      TEXT,
    PRIMARY KEY (target, storage_key),
    FOREIGN KEY (target) REFERENCES replication_targets(target) ON DELETE CASCADE
);

CREATE INDEX idx_replication_tasks_due
    ON replication_tasks(target, backfill, next_attempt_at);
