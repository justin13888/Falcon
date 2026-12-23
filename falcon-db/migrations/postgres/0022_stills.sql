-- PostgreSQL twin of sqlite/0022_stills.sql (adr/0065). Storage forms:
-- 0001_init.sql.
CREATE TABLE stills (
    id             TEXT PRIMARY KEY,
    camera_id      TEXT NOT NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('snapshot', 'thumbnail', 'preview')),
    review_item_id TEXT,
    label          TEXT,
    started_at     TEXT COLLATE "C" NOT NULL,
    ended_at       TEXT COLLATE "C" NOT NULL,
    width          BIGINT NOT NULL,
    height         BIGINT NOT NULL,
    tiles_json     TEXT,
    storage_key    TEXT NOT NULL UNIQUE,
    size_bytes     BIGINT NOT NULL
);

CREATE INDEX idx_stills_time ON stills(started_at);
CREATE INDEX idx_stills_camera_end ON stills(camera_id, kind, ended_at);
CREATE INDEX idx_stills_review_item ON stills(review_item_id);
