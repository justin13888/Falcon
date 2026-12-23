-- The motion-activity series (adr/0070): one row per camera and 10 s bucket
-- analysis looked at. `bucket` counts whole buckets since the Unix epoch, so
-- a coarser series is integer division. `motion_area` is the largest share
-- of the unmasked frame that moved in one frame, 0 to 1; `labels_json` is a
-- sorted JSON string array of the objects active in it.
--
-- `has_footage` is false until the retention sweep finds the sealed chunk
-- that covers the row, or deletes the row for having none. From then on the
-- last such chunk's deletion takes the row with it, or makes this false
-- again when a chunk still open may cover the row.
--
-- No foreign key: analysis may write a moment after its camera is deleted,
-- and the sweep deletes that row as it does any other without footage.
CREATE TABLE activity_buckets (
    camera_id   TEXT NOT NULL,
    bucket      INTEGER NOT NULL,
    motion_area REAL NOT NULL,
    labels_json TEXT NOT NULL,
    has_footage INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (camera_id, bucket)
) WITHOUT ROWID;

CREATE INDEX idx_activity_buckets_unchecked ON activity_buckets(camera_id, bucket)
    WHERE NOT has_footage;
