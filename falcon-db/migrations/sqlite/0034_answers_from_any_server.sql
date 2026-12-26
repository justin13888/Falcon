-- What any of the servers sharing a database must be able to answer for
-- (adr/0088).
--
-- `setup_tokens` holds the SHA-256 of each server's first-run setup token,
-- never the token. Every row goes when the first admin is created.
CREATE TABLE setup_tokens (
    token_hash TEXT PRIMARY KEY,
    replica    TEXT,
    created_at TEXT NOT NULL
);

-- The export jobs of servers that share a database. `replica` is the server
-- that runs the job and has its file; NULL once that server is gone, and the
-- row is then final. A server that is alone keeps its jobs in memory, so on
-- SQLite the table stays empty.
--
-- No foreign key on the camera: a finished job outlasts its camera.
CREATE TABLE export_jobs (
    id               TEXT PRIMARY KEY,
    replica          TEXT,
    owner            TEXT NOT NULL,
    camera_id        TEXT NOT NULL,
    started_at       TEXT NOT NULL,
    ended_at         TEXT NOT NULL,
    speed            INTEGER,
    duration_seconds INTEGER,
    state            TEXT NOT NULL CHECK (state IN ('queued', 'running', 'ready', 'failed')),
    scanned          INTEGER NOT NULL DEFAULT 0,
    total            INTEGER NOT NULL DEFAULT 0,
    size_bytes       INTEGER,
    error            TEXT,
    created_at       TEXT NOT NULL,
    finished_at      TEXT,
    expires_at       TEXT,
    CHECK (speed IS NULL OR duration_seconds IS NULL),
    CHECK ((state IN ('ready', 'failed')) = (finished_at IS NOT NULL)),
    CHECK ((state = 'ready') = (size_bytes IS NOT NULL)),
    CHECK ((state = 'failed') = (error IS NOT NULL)),
    CHECK (replica IS NOT NULL OR state = 'failed')
);
CREATE INDEX idx_export_jobs_replica ON export_jobs(replica);
