-- Event journal (adr/0033): every domain event the bus carries, in the
-- order the journal writer appended it. `seq` is the SSE event id a client
-- sends back as `Last-Event-ID`, so it must only ever grow: AUTOINCREMENT
-- forbids reusing the id of a pruned row, which a plain INTEGER PRIMARY KEY
-- would hand out again once the newest row is deleted.
--
-- `event_id` is the bus envelope's id, unique so a replayed append (a writer
-- restarted mid-batch) cannot journal one event twice. No foreign keys, for
-- the reason detection_events has none: an event outlives the camera it
-- names.
CREATE TABLE event_journal (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id     TEXT NOT NULL UNIQUE,
    occurred_at  TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX idx_event_journal_time ON event_journal(occurred_at);
