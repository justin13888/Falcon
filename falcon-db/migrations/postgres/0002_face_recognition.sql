-- PostgreSQL twin of sqlite/0002_face_recognition.sql. Storage forms:
-- 0001_init.sql.

CREATE TABLE face_identities (
    id          TEXT PRIMARY KEY,
    name        TEXT COLLATE "C" NOT NULL UNIQUE,
    description TEXT,
    created_at  TEXT COLLATE "C" NOT NULL,
    updated_at  TEXT COLLATE "C" NOT NULL
);

CREATE TABLE face_enrollments (
    id                 TEXT PRIMARY KEY,
    identity_id        TEXT NOT NULL,
    embedding          BYTEA NOT NULL,  -- f32 * 512 (little-endian), 2048 bytes
    source_storage_key TEXT,
    created_at         TEXT COLLATE "C" NOT NULL,
    FOREIGN KEY (identity_id) REFERENCES face_identities(id) ON DELETE CASCADE
);

CREATE INDEX idx_face_enrollments_identity ON face_enrollments(identity_id);

CREATE TABLE face_matches (
    id              TEXT PRIMARY KEY,
    camera_id       TEXT NOT NULL,
    identity_id     TEXT NOT NULL,
    enrollment_id   TEXT NOT NULL,
    occurred_at     TEXT COLLATE "C" NOT NULL,
    similarity      REAL NOT NULL,
    bbox_xmin       REAL NOT NULL,
    bbox_ymin       REAL NOT NULL,
    bbox_xmax       REAL NOT NULL,
    bbox_ymax       REAL NOT NULL,
    acknowledged_at TEXT COLLATE "C",
    FOREIGN KEY (identity_id) REFERENCES face_identities(id) ON DELETE CASCADE,
    -- Named so 0008 can drop it.
    CONSTRAINT face_matches_enrollment_id_fkey
        FOREIGN KEY (enrollment_id) REFERENCES face_enrollments(id) ON DELETE CASCADE
);

CREATE INDEX idx_face_matches_identity_time ON face_matches(identity_id, occurred_at DESC);
CREATE INDEX idx_face_matches_camera_time   ON face_matches(camera_id, occurred_at DESC);
