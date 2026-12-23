-- Camera motion-zone runtime override (docs/db/schema.md migration 0006,
-- api/graphql.md zone mutations). NULL = zones are config-managed for this
-- camera (the config file's `cameras.<label>.zones`, or none); non-NULL = a
-- JSON array of zone objects ({"name", "polygon", "sensitivity"}) written by
-- `setCameraZones`, authoritative over the config file until
-- `clearCameraZones` sets it back to NULL.
--
-- 0005 is reserved for `audio_events` (docs/db/schema.md migration 0005).
ALTER TABLE cameras ADD COLUMN zones_json TEXT;
