-- PostgreSQL twin of sqlite/0020_retention_holds.sql (adr/0063). Storage
-- forms: 0001_init.sql. `id` is COLLATE "C" because lists break ties by it,
-- `review_item_id` because the key it is joined to is.
CREATE TABLE retention_holds (
    id             TEXT COLLATE "C" PRIMARY KEY,
    camera_id      TEXT NOT NULL,
    review_item_id TEXT COLLATE "C",
    started_at     TEXT COLLATE "C",
    ended_at       TEXT COLLATE "C",
    export_id      TEXT UNIQUE,
    expires_at     TEXT COLLATE "C",
    created_by     TEXT NOT NULL,
    created_at     TEXT COLLATE "C" NOT NULL,
    CHECK ((review_item_id IS NULL) = (started_at IS NOT NULL)),
    CHECK ((started_at IS NULL) = (ended_at IS NULL)),
    CHECK ((export_id IS NULL) = (expires_at IS NULL)),
    FOREIGN KEY (camera_id)      REFERENCES cameras(id),
    FOREIGN KEY (review_item_id) REFERENCES review_items(id)
);
CREATE INDEX idx_retention_holds_camera ON retention_holds(camera_id);
CREATE INDEX idx_retention_holds_review_item ON retention_holds(review_item_id);
