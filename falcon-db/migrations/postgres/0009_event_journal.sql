-- PostgreSQL twin of sqlite/0009_event_journal.sql (adr/0033): every domain
-- event the bus carries, in append order. `seq` is the SSE event id a
-- client resumes from, so it only ever grows: an identity column never
-- hands a value out twice. Unlike SQLite's AUTOINCREMENT it may skip
-- values (a conflicting or rolled-back insert still draws one).
CREATE TABLE event_journal (
    seq          BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    event_id     TEXT NOT NULL UNIQUE,
    occurred_at  TEXT COLLATE "C" NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX idx_event_journal_time ON event_journal(occurred_at);

-- The highest `seq` a prune deleted. `latest_seq` is the greater of this
-- and the committed `MAX(seq)`, so pruning the newest rows never lowers it.
-- SQLite reads the same mark from `sqlite_sequence`; the identity
-- sequence cannot serve, because it counts values drawn by inserts that
-- have not committed, or never will.
CREATE TABLE event_journal_high_water (
    singleton  BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    pruned_seq BIGINT NOT NULL
);
INSERT INTO event_journal_high_water (pruned_seq) VALUES (0);
