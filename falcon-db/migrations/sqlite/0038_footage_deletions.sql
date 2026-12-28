-- Footage that was deleted (adr/0095): one row for each camera, hour of
-- footage (`hour`, since the Unix epoch) and reason, however many chunks it
-- was. No foreign key: a row outlives its camera.
CREATE TABLE footage_deletions (
    camera_id  TEXT NOT NULL,
    hour       INTEGER NOT NULL,
    reason     TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at   TEXT NOT NULL,
    chunks     INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL,
    deleted_at TEXT NOT NULL,
    PRIMARY KEY (camera_id, hour, reason)
);
