-- PostgreSQL twin of sqlite/0011_camera_masks.sql: the analysis-mask
-- runtime override (adr/0038). NULL = config-managed; otherwise a JSON array
-- of masks.
ALTER TABLE cameras ADD COLUMN masks_json TEXT;
