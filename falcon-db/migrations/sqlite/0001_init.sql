-- Initial schema: cameras, recordings, segments, detection events, system
-- events. All time columns are ISO-8601 strings (sqlx maps DateTime<Utc> to
-- TEXT). All IDs are UUIDv7 stored as TEXT.

CREATE TABLE cameras (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    url          TEXT NOT NULL,
    transport    TEXT NOT NULL DEFAULT 'tcp',
    state        TEXT NOT NULL DEFAULT 'disabled', -- disabled|connecting|healthy|degraded|unhealthy
    state_detail TEXT,
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL
);

CREATE TABLE recordings (
    id         TEXT PRIMARY KEY,
    camera_id  TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at   TEXT,
    status     TEXT NOT NULL DEFAULT 'active', -- active|completed|failed
    FOREIGN KEY (camera_id) REFERENCES cameras(id) ON DELETE CASCADE
);

CREATE INDEX idx_recordings_camera_started ON recordings(camera_id, started_at DESC);
CREATE INDEX idx_recordings_status ON recordings(status, started_at DESC);

CREATE TABLE segments (
    id               TEXT PRIMARY KEY,
    recording_id     TEXT NOT NULL,
    camera_id        TEXT NOT NULL,
    sequence         INTEGER NOT NULL,
    started_at       TEXT NOT NULL,
    duration_seconds REAL NOT NULL,
    size_bytes       INTEGER NOT NULL,
    storage_key      TEXT NOT NULL UNIQUE,
    content_type     TEXT NOT NULL,
    is_keyframe_aligned INTEGER NOT NULL DEFAULT 1,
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
    occurred_at     TEXT NOT NULL,
    label           TEXT NOT NULL,
    confidence      REAL NOT NULL,
    bbox_xmin       REAL NOT NULL,
    bbox_ymin       REAL NOT NULL,
    bbox_xmax       REAL NOT NULL,
    bbox_ymax       REAL NOT NULL,
    acknowledged_at TEXT
);

CREATE INDEX idx_detection_camera_time ON detection_events(camera_id, occurred_at DESC);
CREATE INDEX idx_detection_label_time  ON detection_events(label, occurred_at DESC);

CREATE TABLE system_events (
    id          TEXT PRIMARY KEY,
    occurred_at TEXT NOT NULL,
    component   TEXT NOT NULL,
    severity    TEXT NOT NULL, -- info|warn|error
    message     TEXT NOT NULL,
    details_json TEXT
);

CREATE INDEX idx_system_events_time ON system_events(occurred_at DESC);
