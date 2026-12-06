-- PostgreSQL twin of sqlite/0003_audit.sql. Storage forms: 0001_init.sql.

CREATE TABLE audit_log (
    id           TEXT PRIMARY KEY,
    occurred_at  TEXT COLLATE "C" NOT NULL,
    actor        TEXT NOT NULL,  -- "user:<UserId>" or "system"
    action       TEXT NOT NULL,  -- e.g. "camera.create", "face.enroll"
    resource     TEXT NOT NULL,  -- e.g. "camera"
    resource_id  TEXT,
    details_json TEXT
);

CREATE INDEX idx_audit_time     ON audit_log(occurred_at DESC);
CREATE INDEX idx_audit_resource ON audit_log(resource, occurred_at DESC);
