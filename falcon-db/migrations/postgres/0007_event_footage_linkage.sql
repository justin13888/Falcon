-- PostgreSQL twin of sqlite/0007_event_footage_linkage.sql: link face
-- matches to their footage, deliberately without foreign keys (a reference
-- is a hint, never a guarantee), and index the per-recording event queries.
ALTER TABLE face_matches ADD COLUMN recording_id TEXT;
ALTER TABLE face_matches ADD COLUMN segment_id   TEXT;

CREATE INDEX idx_detection_recording ON detection_events(recording_id, occurred_at DESC);
CREATE INDEX idx_audio_recording     ON audio_events(recording_id, occurred_at DESC);
CREATE INDEX idx_face_match_recording ON face_matches(recording_id, occurred_at DESC);
