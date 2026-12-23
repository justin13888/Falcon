-- The replication outbox (adr/0062): what each off-site target is still
-- owed, kept until the target has it.
--
-- One target per configured replica, named by its store location
-- (adr/0061). `store_id` is the store its backfill last covered: NULL until
-- the first one finishes, and stale once the store there is replaced, which
-- is what makes a new or replaced target get the footage recorded before it.
CREATE TABLE replication_targets (
    target     TEXT PRIMARY KEY,
    store_id   TEXT,
    created_at TEXT NOT NULL
);

-- One pending operation per target and object: a delete replaces the copy it
-- overtakes. `version` counts what replaced it, so an attempt that was
-- running meanwhile cannot settle the newer operation. `next_attempt_at`
-- doubles as the lease of the attempt in progress. `backfill` marks what a
-- new target is owed from before it was one, which live work goes ahead of.
CREATE TABLE replication_tasks (
    target          TEXT NOT NULL,
    storage_key     TEXT NOT NULL,
    op              TEXT NOT NULL CHECK (op IN ('copy', 'delete')),
    backfill        INTEGER NOT NULL DEFAULT 0,
    queued_at       TEXT NOT NULL,
    next_attempt_at TEXT NOT NULL,
    attempts        INTEGER NOT NULL DEFAULT 0,
    version         INTEGER NOT NULL DEFAULT 1,
    last_error      TEXT,
    PRIMARY KEY (target, storage_key),
    FOREIGN KEY (target) REFERENCES replication_targets(target) ON DELETE CASCADE
);

CREATE INDEX idx_replication_tasks_due
    ON replication_tasks(target, backfill, next_attempt_at);
