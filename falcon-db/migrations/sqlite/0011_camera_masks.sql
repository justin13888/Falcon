-- Camera analysis-mask runtime override (adr/0038), the twin of 0006's
-- zones_json. NULL = masks are config-managed for this camera (the config
-- file's `cameras.<label>.masks`, or none); non-NULL = a JSON array of mask
-- objects ({"name", "polygon"}) written through the REST API, authoritative
-- over the config file until cleared back to NULL.
ALTER TABLE cameras ADD COLUMN masks_json TEXT;
