-- Migration 0014 — recording modes, schedules and retention tiers
-- (adr/0043).
--
-- `motion` says whether the motion gate saw motion in the chunk; a camera
-- without a gate marks every chunk, and a chunk recovered after a crash
-- counts as having motion. `tier` is what retention decided the chunk is
-- kept as: `pending` until it is decided, then `continuous` (kept
-- `continuous_days`), `event` (kept the longer of `continuous_days` and
-- `event_days`) or `discard` (deleted at the next sweep).
ALTER TABLE chunks ADD COLUMN motion INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chunks ADD COLUMN tier TEXT NOT NULL DEFAULT 'pending'
    CHECK (tier IN ('pending', 'continuous', 'event', 'discard'));

-- Footage recorded before tiers was kept by one day window: it stays
-- continuous.
UPDATE chunks SET tier = 'continuous', motion = 1;

-- Retention walks one camera's sealed chunks of one tier oldest end first.
CREATE INDEX idx_chunks_camera_tier_end ON chunks(camera_id, tier, ended_at) WHERE state = 'sealed';

-- Recording-settings runtime override, the twin of 0006's zones_json. NULL
-- = the config file's `cameras.<label>.recording` (or the defaults);
-- non-NULL = the settings as JSON, written through the REST API and
-- authoritative over the config file until cleared back to NULL.
ALTER TABLE cameras ADD COLUMN recording_json TEXT;
