-- Which server records each camera when several share one database
-- (adr/0075). `expires_at` counts milliseconds since the Unix epoch by the
-- database's own clock, the only one all of them agree on.
--
-- SQLite has one server, which owns every camera and takes no lease; its
-- tables stay empty.
--
-- `replicas` is the servers running now, each under an id of its own run,
-- and where the others reach it. `camera_leases` is who records a camera: a
-- row past its end is nobody's, and the next server to want it takes it.
CREATE TABLE replicas (
    id         TEXT PRIMARY KEY,
    address    TEXT,
    expires_at INTEGER NOT NULL
);

CREATE TABLE camera_leases (
    camera_id  TEXT PRIMARY KEY,
    holder     TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    FOREIGN KEY (camera_id) REFERENCES cameras(id) ON DELETE CASCADE
);

CREATE INDEX idx_camera_leases_holder ON camera_leases(holder);

-- The replica an open chunk's bytes are spooled at. NULL for a chunk of a
-- server that is alone, or from before this migration.
ALTER TABLE chunks ADD COLUMN writer TEXT;
