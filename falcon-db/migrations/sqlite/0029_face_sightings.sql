-- Faces seen (adr/0074): one row per tracked person who showed a face,
-- recognised or not. `label` is known, unknown or cant_tell; `identity_id`
-- is set exactly when it is known. Nothing here could recognise anybody.
--
-- No foreign keys: like a detection, a sighting outlives its camera and its
-- footage. Deleting an identity resets its sightings to cant_tell.
CREATE TABLE face_sightings (
    id             TEXT PRIMARY KEY,
    camera_id      TEXT NOT NULL,
    recording_id   TEXT,
    segment_id     TEXT,
    review_item_id TEXT,
    occurred_at    TEXT NOT NULL,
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

-- Every review item a sighting's person was in view during.
-- `face_sightings.review_item_id` is the one open when the face was first
-- seen, if any: it stays NULL when only later items are linked.
CREATE TABLE face_sighting_items (
    review_item_id TEXT NOT NULL,
    sighting_id    TEXT NOT NULL,
    PRIMARY KEY (review_item_id, sighting_id)
);

-- Faces kept so that somebody may be enrolled from them. `embedding` and
-- `thumbnail` are sealed under the camera's data key. Rows expire, are
-- capped in number, and go with their camera.
CREATE TABLE unassigned_faces (
    id          TEXT PRIMARY KEY,
    sighting_id TEXT NOT NULL,
    camera_id   TEXT NOT NULL,
    seen_at     TEXT NOT NULL,
    embedding   BLOB NOT NULL,
    thumbnail   BLOB NOT NULL,
    FOREIGN KEY (camera_id) REFERENCES cameras(id) ON DELETE CASCADE
);

CREATE INDEX idx_unassigned_faces_time ON unassigned_faces(seen_at DESC);
CREATE INDEX idx_unassigned_faces_camera ON unassigned_faces(camera_id);
