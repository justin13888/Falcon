-- PostgreSQL twin of sqlite/0036_recording_writer.sql (adr/0092).
ALTER TABLE recordings ADD COLUMN writer TEXT;
