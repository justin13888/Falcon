-- Migration 0004 — recording init segment key.
--
-- The recorder writes each recording's init.m4s once, immediately after
-- `recordings.start`, and records its storage key here. HLS then reads the
-- init-segment key straight from the recording row instead of reconstructing
-- it from a media segment's key. Nullable because pre-0004 rows and
-- recordings that died before the init upload have no key.
ALTER TABLE recordings ADD COLUMN init_storage_key TEXT;
