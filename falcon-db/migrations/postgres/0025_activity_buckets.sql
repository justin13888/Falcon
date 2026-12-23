-- PostgreSQL twin of sqlite/0025_activity_buckets.sql (adr/0069). Storage
-- forms: 0001_init.sql.
CREATE TABLE activity_buckets (
    camera_id   TEXT NOT NULL,
    bucket      BIGINT NOT NULL,
    motion_area REAL NOT NULL,
    labels_json TEXT NOT NULL,
    has_footage BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (camera_id, bucket)
);

CREATE INDEX idx_activity_buckets_unchecked ON activity_buckets(camera_id, bucket)
    WHERE NOT has_footage;
