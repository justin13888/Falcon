-- Migration 0010 — chunked storage and the fragment byte-range index
-- (adr/0008, adr/0036).
--
-- Footage is stored as chunks: objects of about a minute, each the
-- concatenation of fragments of about two seconds. A `segments` row is one
-- fragment, and now names where its bytes lie: `storage_key` is its
-- chunk's key, shared with the chunk's other fragments, and `byte_offset`
-- plus `size_bytes` is its range inside the chunk.
--
-- A chunk is `open` while the recorder appends to it in the local spool and
-- `sealed` once it is uploaded. Retention deletes whole sealed chunks, and
-- their fragment rows go with them (ON DELETE CASCADE). A chunk still
-- `open` at boot was left by a crash and is reconciled against the bytes
-- that survived before any camera starts.
CREATE TABLE chunks (
    storage_key  TEXT PRIMARY KEY,
    recording_id TEXT NOT NULL,
    camera_id    TEXT NOT NULL,
    started_at   TEXT NOT NULL,
    -- End of the last fragment once sealed; equal to `started_at` while
    -- open, because only a sealed chunk is ever judged by its end.
    ended_at     TEXT NOT NULL,
    size_bytes   INTEGER NOT NULL DEFAULT 0,
    state        TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'sealed')),
    FOREIGN KEY (recording_id) REFERENCES recordings(id) ON DELETE CASCADE
);

-- Per-camera retention and fleet-wide eviction both walk sealed chunks
-- oldest-end first; boot recovery walks the open ones.
CREATE INDEX idx_chunks_camera_sealed_end ON chunks(camera_id, ended_at) WHERE state = 'sealed';
CREATE INDEX idx_chunks_sealed_end        ON chunks(ended_at) WHERE state = 'sealed';
CREATE INDEX idx_chunks_open              ON chunks(state) WHERE state = 'open';

-- Every existing segment was its own object: it becomes a sealed
-- one-fragment chunk, its bytes at offset 0. Its end is approximated by its
-- start, which makes retention judge it at most one segment early.
INSERT INTO chunks (storage_key, recording_id, camera_id, started_at, ended_at, size_bytes, state)
SELECT storage_key, recording_id, camera_id, started_at, started_at, size_bytes, 'sealed'
FROM segments;

-- `storage_key` is no longer unique per row, so the table is rebuilt.
CREATE TABLE segments_v2 (
    id                  TEXT PRIMARY KEY,
    recording_id        TEXT NOT NULL,
    camera_id           TEXT NOT NULL,
    sequence            INTEGER NOT NULL,
    started_at          TEXT NOT NULL,
    duration_seconds    REAL NOT NULL,
    -- Stored length of the fragment in its chunk: the sealed length when
    -- encryption is on.
    size_bytes          INTEGER NOT NULL,
    storage_key         TEXT NOT NULL,
    byte_offset         INTEGER NOT NULL,
    content_type        TEXT NOT NULL,
    is_keyframe_aligned INTEGER NOT NULL DEFAULT 1,
    FOREIGN KEY (recording_id) REFERENCES recordings(id) ON DELETE CASCADE,
    FOREIGN KEY (storage_key) REFERENCES chunks(storage_key) ON DELETE CASCADE,
    UNIQUE (recording_id, sequence),
    UNIQUE (storage_key, byte_offset)
);

INSERT INTO segments_v2
    (id, recording_id, camera_id, sequence, started_at, duration_seconds, size_bytes,
     storage_key, byte_offset, content_type, is_keyframe_aligned)
SELECT id, recording_id, camera_id, sequence, started_at, duration_seconds, size_bytes,
       storage_key, 0, content_type, is_keyframe_aligned
FROM segments;

DROP TABLE segments;
ALTER TABLE segments_v2 RENAME TO segments;

CREATE INDEX idx_segments_camera_started ON segments(camera_id, started_at DESC);
CREATE INDEX idx_segments_recording_seq  ON segments(recording_id, sequence);
