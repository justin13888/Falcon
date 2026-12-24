-- PostgreSQL twin of sqlite/0030_camera_leases.sql (adr/0075). Storage
-- forms: 0001_init.sql.
CREATE TABLE replicas (
    id         TEXT PRIMARY KEY,
    address    TEXT,
    expires_at BIGINT NOT NULL
);

CREATE TABLE camera_leases (
    camera_id  TEXT PRIMARY KEY,
    holder     TEXT NOT NULL,
    expires_at BIGINT NOT NULL,
    FOREIGN KEY (camera_id) REFERENCES cameras(id) ON DELETE CASCADE
);

CREATE INDEX idx_camera_leases_holder ON camera_leases(holder);

ALTER TABLE chunks ADD COLUMN writer TEXT;
