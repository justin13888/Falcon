-- Still frames (adr/0065): one row per stored JPEG, cut from a frame
-- analysis had decoded. A `snapshot` and a `thumbnail` show the review item
-- they name; a `preview` is a sheet of small frames covering
-- `started_at`..`ended_at`, cut up as `tiles_json` says (NULL otherwise).
--
-- No foreign keys: a row is what names its object, so deleting a camera
-- must leave its stills' rows for retention to delete with their objects.
CREATE TABLE stills (
    id             TEXT PRIMARY KEY,
    camera_id      TEXT NOT NULL,
    kind           TEXT NOT NULL CHECK (kind IN ('snapshot', 'thumbnail', 'preview')),
    review_item_id TEXT,
    label          TEXT,
    started_at     TEXT NOT NULL,
    ended_at       TEXT NOT NULL,
    width          INTEGER NOT NULL,
    height         INTEGER NOT NULL,
    tiles_json     TEXT,
    storage_key    TEXT NOT NULL UNIQUE,
    size_bytes     INTEGER NOT NULL
);

CREATE INDEX idx_stills_time ON stills(started_at);
CREATE INDEX idx_stills_camera_end ON stills(camera_id, kind, ended_at);
CREATE INDEX idx_stills_review_item ON stills(review_item_id);
