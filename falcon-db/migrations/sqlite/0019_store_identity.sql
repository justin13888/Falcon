-- Store identity (adr/0061): what the marker object in each persistent
-- storage backend is checked against before Falcon writes or deletes there.
--
-- `database_identity` is this database's own id, in one row written when it
-- is first read. A restored backup keeps it.
CREATE TABLE database_identity (
    id   INTEGER PRIMARY KEY CHECK (id = 1),
    uuid TEXT NOT NULL
);

-- One row per store. `location` is where the configuration last found it.
-- `open_sequence`, `open_id` and `opened_at` are its last completed open,
-- all NULL until the first one completes. `claim_id` names the process
-- opening it now and `claimed_at` since when, so processes sharing this
-- database open a store one at a time; a claim nobody released goes stale.
CREATE TABLE stores (
    id            TEXT PRIMARY KEY,
    location      TEXT NOT NULL UNIQUE,
    open_sequence INTEGER,
    open_id       TEXT,
    opened_at     TEXT,
    claim_id      TEXT,
    claimed_at    TEXT,
    created_at    TEXT NOT NULL
);
