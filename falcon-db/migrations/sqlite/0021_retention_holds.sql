-- Retention holds (adr/0064): footage no retention pass, quota or
-- disk-pressure eviction deletes while a hold on it is active.
--
-- A hold is on a review item, whose span is read from `review_items` at
-- each check so it follows an item still open, or on the range from
-- `started_at` to `ended_at`. A chunk is held while it overlaps any active
-- hold of its camera.
--
-- An export job holds its range too, naming itself in `export_id`. Jobs do
-- not survive a restart, so its hold is a lease: the running job renews
-- `expires_at`, and past it the hold is inactive.
--
-- No ON DELETE: a camera with a hold cannot be deleted, since its footage
-- would go with it.
CREATE TABLE retention_holds (
    id             TEXT PRIMARY KEY,
    camera_id      TEXT NOT NULL,
    review_item_id TEXT,
    started_at     TEXT,
    ended_at       TEXT,
    export_id      TEXT UNIQUE,
    expires_at     TEXT,
    created_by     TEXT NOT NULL,
    created_at     TEXT NOT NULL,
    CHECK ((review_item_id IS NULL) = (started_at IS NOT NULL)),
    CHECK ((started_at IS NULL) = (ended_at IS NULL)),
    CHECK ((export_id IS NULL) = (expires_at IS NULL)),
    FOREIGN KEY (camera_id)      REFERENCES cameras(id),
    FOREIGN KEY (review_item_id) REFERENCES review_items(id)
);
CREATE INDEX idx_retention_holds_camera ON retention_holds(camera_id);
CREATE INDEX idx_retention_holds_review_item ON retention_holds(review_item_id);
