-- Audio events (db/schema.md migration 0005): one row per accepted sound
-- classification (cv/audio.md). Deliberate structural twin of
-- detection_events — same id/time/label/confidence/acknowledgement shape,
-- same no-foreign-keys rule (D6: events survive entity deletion and event
-- ingest never fails because a camera was deleted mid-flight), minus the
-- bbox columns, which have no meaning for a sound event.
CREATE TABLE audio_events (
    id              TEXT PRIMARY KEY,
    camera_id       TEXT NOT NULL,
    recording_id    TEXT,
    segment_id      TEXT,
    occurred_at     TEXT NOT NULL,
    label           TEXT NOT NULL,
    confidence      REAL NOT NULL,
    acknowledged_at TEXT
);
CREATE INDEX idx_audio_camera_time ON audio_events(camera_id, occurred_at DESC);
CREATE INDEX idx_audio_label_time  ON audio_events(label, occurred_at DESC);
