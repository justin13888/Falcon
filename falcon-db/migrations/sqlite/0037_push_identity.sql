-- This installation's key towards browsers' push services (adr/0094), sealed
-- under a data key. One row, written by whichever server first needs it.
-- Every subscription is bound to it, so it is never replaced.
CREATE TABLE push_identity (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    key_sealed BLOB NOT NULL,
    created_at TEXT NOT NULL
);
