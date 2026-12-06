-- PostgreSQL twin of sqlite/0006_camera_zones.sql: the motion-zone runtime
-- override. NULL = config-managed; otherwise a JSON array of zones.
ALTER TABLE cameras ADD COLUMN zones_json TEXT;
