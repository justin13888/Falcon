-- The key this installation signs exports with (adr/0098), sealed under a
-- data key. One row, written by whichever server first needs it, and never
-- replaced: it is what everything it ever signed is checked with.
CREATE TABLE export_identity (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    key_sealed BLOB NOT NULL,
    created_at TEXT NOT NULL
);
