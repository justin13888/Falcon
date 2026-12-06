-- PostgreSQL twin of sqlite/0001_init.sql: the same tables, columns and
-- indexes, read and written by the same repository code (adr/0037).
--
-- Storage forms match SQLite's, so one query text and one row decoder
-- serve both backends:
--   * IDs are UUIDv7 as canonical hyphenated TEXT.
--   * Timestamps are fixed-width RFC 3339 TEXT (falcon-db/src/time.rs) in
--     COLLATE "C", so they compare byte by byte, as SQLite's do, whatever
--     the database's default collation. Columns a query sorts by name are
--     COLLATE "C" for the same reason.
--   * Integers are BIGINT (SQLite INTEGER is 64-bit), f64 is DOUBLE
--     PRECISION, f32 is REAL, booleans are BOOLEAN.
--
-- A migration here keeps its SQLite twin's number, so one ordinal names one
-- schema change on both backends.

CREATE TABLE cameras (
    id           TEXT PRIMARY KEY,
    name         TEXT COLLATE "C" NOT NULL,
    url          TEXT NOT NULL,
    transport    TEXT NOT NULL DEFAULT 'tcp',
    state        TEXT NOT NULL DEFAULT 'disabled', -- disabled|connecting|healthy|degraded|unhealthy
    state_detail TEXT,
    created_at   TEXT COLLATE "C" NOT NULL,
    updated_at   TEXT COLLATE "C" NOT NULL
);

CREATE TABLE recordings (
    id         TEXT PRIMARY KEY,
    camera_id  TEXT NOT NULL,
    started_at TEXT COLLATE "C" NOT NULL,
    ended_at   TEXT COLLATE "C",
    status     TEXT NOT NULL DEFAULT 'active', -- active|completed|failed
    FOREIGN KEY (camera_id) REFERENCES cameras(id) ON DELETE CASCADE
);

CREATE INDEX idx_recordings_camera_started ON recordings(camera_id, started_at DESC);
CREATE INDEX idx_recordings_status ON recordings(status, started_at DESC);

CREATE TABLE segments (
    id               TEXT PRIMARY KEY,
    recording_id     TEXT NOT NULL,
    camera_id        TEXT NOT NULL,
    sequence         BIGINT NOT NULL,
    started_at       TEXT COLLATE "C" NOT NULL,
    duration_seconds DOUBLE PRECISION NOT NULL,
    size_bytes       BIGINT NOT NULL,
    storage_key      TEXT NOT NULL UNIQUE,
    content_type     TEXT NOT NULL,
    is_keyframe_aligned BOOLEAN NOT NULL DEFAULT TRUE,
    FOREIGN KEY (recording_id) REFERENCES recordings(id) ON DELETE CASCADE,
    UNIQUE (recording_id, sequence)
);

CREATE INDEX idx_segments_camera_started ON segments(camera_id, started_at DESC);
CREATE INDEX idx_segments_recording_seq  ON segments(recording_id, sequence);

CREATE TABLE detection_events (
    id              TEXT PRIMARY KEY,
    camera_id       TEXT NOT NULL,
    recording_id    TEXT,
    segment_id      TEXT,
    occurred_at     TEXT COLLATE "C" NOT NULL,
    label           TEXT NOT NULL,
    confidence      REAL NOT NULL,
    bbox_xmin       REAL NOT NULL,
    bbox_ymin       REAL NOT NULL,
    bbox_xmax       REAL NOT NULL,
    bbox_ymax       REAL NOT NULL,
    acknowledged_at TEXT COLLATE "C"
);

CREATE INDEX idx_detection_camera_time ON detection_events(camera_id, occurred_at DESC);
CREATE INDEX idx_detection_label_time  ON detection_events(label, occurred_at DESC);

CREATE TABLE system_events (
    id          TEXT PRIMARY KEY,
    occurred_at TEXT COLLATE "C" NOT NULL,
    component   TEXT NOT NULL,
    severity    TEXT NOT NULL, -- info|warn|error
    message     TEXT NOT NULL,
    details_json TEXT
);

CREATE INDEX idx_system_events_time ON system_events(occurred_at DESC);
