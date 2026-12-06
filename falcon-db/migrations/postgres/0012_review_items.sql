-- PostgreSQL twin of sqlite/0012_review_items.sql: review items (adr/0038)
-- without foreign keys, and each detection's review item. The timestamps
-- and `id` are COLLATE "C" because lists order by (started_at, id) byte by
-- byte, as on SQLite (adr/0037).
CREATE TABLE review_items (
    id                TEXT COLLATE "C" PRIMARY KEY,
    camera_id         TEXT NOT NULL,
    severity          TEXT NOT NULL,
    started_at        TEXT COLLATE "C" NOT NULL,
    ended_at          TEXT COLLATE "C",
    labels_json       TEXT NOT NULL,
    zones_json        TEXT NOT NULL,
    recording_id      TEXT,
    segment_id        TEXT,
    acknowledged_at   TEXT COLLATE "C",
    bookmarked_at     TEXT COLLATE "C",
    false_positive_at TEXT COLLATE "C"
);
CREATE INDEX idx_review_items_time ON review_items(started_at);
CREATE INDEX idx_review_items_camera_time ON review_items(camera_id, started_at);

ALTER TABLE detection_events ADD COLUMN review_item_id TEXT;
CREATE INDEX idx_detection_events_review_item ON detection_events(review_item_id);
