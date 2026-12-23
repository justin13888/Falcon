-- Stop a single enrollment deletion from destroying match history.
--
-- 0002 gave `face_matches.enrollment_id` an `ON DELETE CASCADE` to
-- `face_enrollments`. It was inert while nothing deleted an enrollment;
-- `deleteFaceEnrollment` makes it reachable, and with `foreign_keys`
-- enabled on every pool (falcon-db/src/pool.rs) it means dropping one bad
-- enrollment silently deletes every match that enrollment ever produced.
--
-- That inverts the mutation's purpose. Removing a mis-cropped face is a
-- correction to *future* matching; the matches already recorded are history,
-- and in a surveillance system history is the product. Erasing a person's
-- recorded appearances is `deleteFaceIdentity`'s job, asked for
-- deliberately -- so that cascade stays exactly as it was.
--
-- `enrollment_id` becomes what `recording_id` and `segment_id` already are
-- after 0007: a hint to resolve, never a guarantee the referent still
-- exists. It stays NOT NULL, because every match was produced by some
-- enrollment and recording which one remains true after that enrollment is
-- gone; what changes is that the row may now dangle instead of forcing the
-- match away with it.
--
-- SQLite cannot drop a foreign key in place, so the table is rebuilt. No
-- other table references `face_matches`, so the drop and rename touch
-- nothing else.

CREATE TABLE face_matches_new (
    id              TEXT PRIMARY KEY,
    camera_id       TEXT NOT NULL,
    identity_id     TEXT NOT NULL,
    enrollment_id   TEXT NOT NULL,
    occurred_at     TEXT NOT NULL,
    similarity      REAL NOT NULL,
    bbox_xmin       REAL NOT NULL,
    bbox_ymin       REAL NOT NULL,
    bbox_xmax       REAL NOT NULL,
    bbox_ymax       REAL NOT NULL,
    acknowledged_at TEXT,
    recording_id    TEXT,
    segment_id      TEXT,
    -- Deleting a person still takes their recorded matches with them.
    FOREIGN KEY (identity_id) REFERENCES face_identities(id) ON DELETE CASCADE
    -- Deliberately NO foreign key on enrollment_id: see above.
);

INSERT INTO face_matches_new
    (id, camera_id, identity_id, enrollment_id, occurred_at, similarity,
     bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, acknowledged_at,
     recording_id, segment_id)
SELECT
     id, camera_id, identity_id, enrollment_id, occurred_at, similarity,
     bbox_xmin, bbox_ymin, bbox_xmax, bbox_ymax, acknowledged_at,
     recording_id, segment_id
FROM face_matches;

DROP TABLE face_matches;
ALTER TABLE face_matches_new RENAME TO face_matches;

-- Recreate every index the dropped table carried (0002, 0007).
CREATE INDEX idx_face_matches_identity_time ON face_matches(identity_id, occurred_at DESC);
CREATE INDEX idx_face_matches_camera_time   ON face_matches(camera_id, occurred_at DESC);
CREATE INDEX idx_face_match_recording       ON face_matches(recording_id, occurred_at DESC);
