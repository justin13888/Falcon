-- PostgreSQL twin of sqlite/0034_answers_from_any_server.sql (adr/0088).
-- Storage forms: 0001_init.sql.
CREATE TABLE setup_tokens (
    token_hash TEXT PRIMARY KEY,
    replica    TEXT,
    created_at TEXT COLLATE "C" NOT NULL
);

CREATE TABLE export_jobs (
    id               TEXT COLLATE "C" PRIMARY KEY,
    replica          TEXT,
    owner            TEXT NOT NULL,
    camera_id        TEXT NOT NULL,
    started_at       TEXT COLLATE "C" NOT NULL,
    ended_at         TEXT COLLATE "C" NOT NULL,
    speed            BIGINT,
    duration_seconds BIGINT,
    state            TEXT NOT NULL CHECK (state IN ('queued', 'running', 'ready', 'failed')),
    scanned          BIGINT NOT NULL DEFAULT 0,
    total            BIGINT NOT NULL DEFAULT 0,
    size_bytes       BIGINT,
    error            TEXT,
    created_at       TEXT COLLATE "C" NOT NULL,
    finished_at      TEXT COLLATE "C",
    expires_at       TEXT COLLATE "C",
    CHECK (speed IS NULL OR duration_seconds IS NULL),
    CHECK ((state IN ('ready', 'failed')) = (finished_at IS NOT NULL)),
    CHECK ((state = 'ready') = (size_bytes IS NOT NULL)),
    CHECK ((state = 'failed') = (error IS NOT NULL)),
    CHECK (replica IS NOT NULL OR state = 'failed')
);
CREATE INDEX idx_export_jobs_replica ON export_jobs(replica);
