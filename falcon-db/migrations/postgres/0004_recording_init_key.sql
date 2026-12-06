-- PostgreSQL twin of sqlite/0004_recording_init_key.sql: the storage key of
-- each recording's init segment.
ALTER TABLE recordings ADD COLUMN init_storage_key TEXT;
