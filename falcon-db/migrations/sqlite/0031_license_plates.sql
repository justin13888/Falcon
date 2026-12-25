-- A licence plate that was read (adr/0080): the text, on a detection labelled
-- `license_plate` and on no other. Such a row is deleted once the segment it
-- names is no longer stored; every other detection outlives its footage.
ALTER TABLE detection_events ADD COLUMN plate TEXT;

-- For the retention sweep, which looks at every plate still stored.
CREATE INDEX idx_detection_events_plate ON detection_events(occurred_at)
    WHERE plate IS NOT NULL;
