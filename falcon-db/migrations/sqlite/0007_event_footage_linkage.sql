-- Link face matches to the footage that produced them.
--
-- `detection_events` and `audio_events` have carried nullable
-- `recording_id` / `segment_id` since 0001 and 0005; `face_matches` never
-- had them, so a face match could not be resolved to video even in
-- principle. Add them with the same shape and the same nullability.
--
-- Deliberately NO foreign keys, matching `detection_events` and
-- `audio_events` (0005): metadata and segment bytes are two planes with no
-- transactional coupling (db/schema.md), a segment id is allocated when the
-- segment starts accumulating rather than when its row lands, and retention
-- deletes segments long before the events that referenced them. A reference
-- here is a hint to resolve, never a guarantee of existence, and an event
-- must outlive the footage it names rather than being cascaded away with it.
--
-- Existing rows keep NULL: they were recorded before linkage existed and
-- there is no honest value to backfill.
ALTER TABLE face_matches ADD COLUMN recording_id TEXT;
ALTER TABLE face_matches ADD COLUMN segment_id   TEXT;

-- Resolving "what happened in this recording" is the query the linkage
-- exists to serve; without an index it is a full scan of the events table.
CREATE INDEX idx_detection_recording ON detection_events(recording_id, occurred_at DESC);
CREATE INDEX idx_audio_recording     ON audio_events(recording_id, occurred_at DESC);
CREATE INDEX idx_face_match_recording ON face_matches(recording_id, occurred_at DESC);
