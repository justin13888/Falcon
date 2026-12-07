-- Envelope encryption (adr/0049): the data keys (DEKs) that seal footage,
-- init segments and camera credentials, each wrapped under the master key
-- (KEK). Footage names its DEK by `id`; rotation rewrites `kek_id` and
-- `wrapped` and nothing else.
--
-- `scope` is the camera id a DEK belongs to, or 'system' for objects no
-- camera owns; `day` is the UTC date (`YYYY-MM-DD`) it was made for. One
-- DEK per scope and day. `kek_id` names the KEK that wraps it, a
-- fingerprint of that key, never the key.
CREATE TABLE data_keys (
    id         TEXT PRIMARY KEY,
    scope      TEXT NOT NULL,
    day        TEXT NOT NULL,
    kek_id     TEXT NOT NULL,
    wrapped    BLOB NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE (scope, day)
);

CREATE INDEX idx_data_keys_kek ON data_keys(kek_id);
