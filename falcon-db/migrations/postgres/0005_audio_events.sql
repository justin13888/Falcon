-- PostgreSQL twin of sqlite/0005_audio_events.sql: one row per accepted
-- sound classification, the structural twin of detection_events without the
-- bbox columns and, like it, without foreign keys.
CREATE TABLE audio_events (
    id              TEXT PRIMARY KEY,
    camera_id       TEXT NOT NULL,
    recording_id    TEXT,
    segment_id      TEXT,
    occurred_at     TEXT COLLATE "C" NOT NULL,
    label           TEXT NOT NULL,
    confidence      REAL NOT NULL,
    acknowledged_at TEXT COLLATE "C"
);
CREATE INDEX idx_audio_camera_time ON audio_events(camera_id, occurred_at DESC);
CREATE INDEX idx_audio_label_time  ON audio_events(label, occurred_at DESC);
