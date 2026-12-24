-- PostgreSQL twin of sqlite/0029_face_sightings.sql (adr/0074). Storage
-- forms: 0001_init.sql.
CREATE TABLE face_sightings (
    id             TEXT PRIMARY KEY,
    camera_id      TEXT NOT NULL,
    recording_id   TEXT,
    segment_id     TEXT,
    review_item_id TEXT,
    occurred_at    TEXT COLLATE "C" NOT NULL,
    label          TEXT NOT NULL,
    identity_id    TEXT,
    confidence     REAL NOT NULL,
    bbox_xmin      REAL NOT NULL,
    bbox_ymin      REAL NOT NULL,
    bbox_xmax      REAL NOT NULL,
    bbox_ymax      REAL NOT NULL
);

CREATE INDEX idx_face_sightings_time ON face_sightings(occurred_at DESC);
CREATE INDEX idx_face_sightings_camera_time ON face_sightings(camera_id, occurred_at DESC);
CREATE INDEX idx_face_sightings_identity ON face_sightings(identity_id);

CREATE TABLE face_sighting_items (
    review_item_id TEXT NOT NULL,
    sighting_id    TEXT NOT NULL,
    PRIMARY KEY (review_item_id, sighting_id)
);

CREATE TABLE unassigned_faces (
    id          TEXT PRIMARY KEY,
    sighting_id TEXT NOT NULL,
    camera_id   TEXT NOT NULL,
    seen_at     TEXT COLLATE "C" NOT NULL,
    embedding   BYTEA NOT NULL,
    thumbnail   BYTEA NOT NULL,
    FOREIGN KEY (camera_id) REFERENCES cameras(id) ON DELETE CASCADE
);

CREATE INDEX idx_unassigned_faces_time ON unassigned_faces(seen_at DESC);
CREATE INDEX idx_unassigned_faces_camera ON unassigned_faces(camera_id);
