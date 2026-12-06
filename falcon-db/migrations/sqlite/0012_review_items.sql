-- Review items (adr/0038): one camera's tracked objects grouped into one
-- event to review. Analysis owns every column up to `zones_json` and
-- rewrites them as the item grows and closes; the three marks are a
-- reviewer's, written only through the API, and an analysis upsert never
-- touches them. No foreign keys, for the reason detection_events has none:
-- an item outlives the camera and the footage it names.
--
-- `labels_json` and `zones_json` are sorted JSON string arrays. `ended_at`
-- is NULL while the item is open.
CREATE TABLE review_items (
    id                TEXT PRIMARY KEY,
    camera_id         TEXT NOT NULL,
    severity          TEXT NOT NULL,
    started_at        TEXT NOT NULL,
    ended_at          TEXT,
    labels_json       TEXT NOT NULL,
    zones_json        TEXT NOT NULL,
    recording_id      TEXT,
    segment_id        TEXT,
    acknowledged_at   TEXT,
    bookmarked_at     TEXT,
    false_positive_at TEXT
);
CREATE INDEX idx_review_items_time ON review_items(started_at);
CREATE INDEX idx_review_items_camera_time ON review_items(camera_id, started_at);

-- Each detection names the review item it was reported under, so an item
-- lists its detections. NULL for detections no item grouped.
ALTER TABLE detection_events ADD COLUMN review_item_id TEXT;
CREATE INDEX idx_detection_events_review_item ON detection_events(review_item_id);
