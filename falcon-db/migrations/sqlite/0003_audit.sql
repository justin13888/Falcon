-- Append-only audit trail of user / system actions. Surfaced through the
-- GraphQL API for admins; never pruned automatically.

CREATE TABLE audit_log (
    id           TEXT PRIMARY KEY,
    occurred_at  TEXT NOT NULL,
    actor        TEXT NOT NULL,  -- "user:<UserId>" or "system"
    action       TEXT NOT NULL,  -- e.g. "camera.create", "face.enroll"
    resource     TEXT NOT NULL,  -- e.g. "camera"
    resource_id  TEXT,
    details_json TEXT
);

CREATE INDEX idx_audit_time     ON audit_log(occurred_at DESC);
CREATE INDEX idx_audit_resource ON audit_log(resource, occurred_at DESC);
