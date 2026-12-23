-- Migration 0010 — chunked storage and the fragment byte-range index
-- (adr/0008, adr/0036). PostgreSQL twin of migrations/sqlite/0010 (adr/0037).
--
-- A `segments` row is one fragment: `storage_key` names its chunk, shared
-- with the chunk's other fragments, and `byte_offset` plus `size_bytes` is
-- its range inside the chunk. Retention deletes whole sealed chunks, and
-- their fragment rows go with them (ON DELETE CASCADE).
CREATE TABLE chunks (
    storage_key  TEXT PRIMARY KEY,
    recording_id TEXT NOT NULL,
    camera_id    TEXT NOT NULL,
    started_at   TEXT COLLATE "C" NOT NULL,
    -- End of the last fragment once sealed; equal to `started_at` while open.
    ended_at     TEXT COLLATE "C" NOT NULL,
    size_bytes   BIGINT NOT NULL DEFAULT 0,
    state        TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'sealed')),
    FOREIGN KEY (recording_id) REFERENCES recordings(id) ON DELETE CASCADE
);

CREATE INDEX idx_chunks_camera_sealed_end ON chunks(camera_id, ended_at) WHERE state = 'sealed';
CREATE INDEX idx_chunks_sealed_end        ON chunks(ended_at) WHERE state = 'sealed';
CREATE INDEX idx_chunks_open              ON chunks(state) WHERE state = 'open';

-- Every existing segment was its own object: it becomes a sealed
-- one-fragment chunk at offset 0, as on SQLite.
INSERT INTO chunks (storage_key, recording_id, camera_id, started_at, ended_at, size_bytes, state)
SELECT storage_key, recording_id, camera_id, started_at, started_at, size_bytes, 'sealed'
FROM segments;

-- `storage_key` is no longer unique per row. PostgreSQL alters the table in
-- place where SQLite rebuilds it; the resulting constraints are the same.
ALTER TABLE segments DROP CONSTRAINT segments_storage_key_key;
ALTER TABLE segments ADD COLUMN byte_offset BIGINT NOT NULL DEFAULT 0;
ALTER TABLE segments ALTER COLUMN byte_offset DROP DEFAULT;
ALTER TABLE segments
    ADD FOREIGN KEY (storage_key) REFERENCES chunks(storage_key) ON DELETE CASCADE;
ALTER TABLE segments ADD UNIQUE (storage_key, byte_offset);
