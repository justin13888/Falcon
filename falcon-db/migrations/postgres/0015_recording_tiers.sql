-- Migration 0015 — recording modes, schedules and retention tiers
-- (adr/0044). PostgreSQL twin of migrations/sqlite/0015 (adr/0037).
--
-- `motion` says whether the motion gate saw motion in the chunk. `tier` is
-- what retention decided the chunk is kept as: `pending` until decided,
-- then `continuous`, `event` or `discard`.
ALTER TABLE chunks ADD COLUMN motion BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE chunks ADD COLUMN tier TEXT NOT NULL DEFAULT 'pending'
    CHECK (tier IN ('pending', 'continuous', 'event', 'discard'));

-- Footage recorded before tiers was kept by one day window: it stays
-- continuous.
UPDATE chunks SET tier = 'continuous', motion = TRUE;

CREATE INDEX idx_chunks_camera_tier_end ON chunks(camera_id, tier, ended_at) WHERE state = 'sealed';

-- Recording-settings runtime override. NULL = config-managed; otherwise
-- the settings as JSON.
ALTER TABLE cameras ADD COLUMN recording_json TEXT;
