-- PostgreSQL twin of sqlite/0031_license_plates.sql (adr/0080).
ALTER TABLE detection_events ADD COLUMN plate TEXT;

CREATE INDEX idx_detection_events_plate ON detection_events(occurred_at)
    WHERE plate IS NOT NULL;
