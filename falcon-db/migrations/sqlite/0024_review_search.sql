-- Review search (adr/0068): what a search filters review items by, as rows
-- an index reaches, and which user has reviewed which item.
--
-- `review_item_labels` and `review_item_zones` mirror `labels_json` and
-- `zones_json`, rewritten with them by every analysis upsert. `score` is the
-- best confidence a track of that label had, NULL when it is not known.
CREATE TABLE review_item_labels (
    review_item_id TEXT NOT NULL,
    label          TEXT NOT NULL,
    score          REAL,
    PRIMARY KEY (review_item_id, label),
    FOREIGN KEY (review_item_id) REFERENCES review_items(id) ON DELETE CASCADE
);

CREATE TABLE review_item_zones (
    review_item_id TEXT NOT NULL,
    zone           TEXT NOT NULL,
    PRIMARY KEY (review_item_id, zone),
    FOREIGN KEY (review_item_id) REFERENCES review_items(id) ON DELETE CASCADE
);

-- One user's own mark, beside the acknowledgement every user shares.
CREATE TABLE user_reviews (
    user_id        TEXT NOT NULL,
    review_item_id TEXT NOT NULL,
    reviewed_at    TEXT NOT NULL,
    PRIMARY KEY (user_id, review_item_id),
    FOREIGN KEY (user_id)        REFERENCES users(id)        ON DELETE CASCADE,
    FOREIGN KEY (review_item_id) REFERENCES review_items(id) ON DELETE CASCADE
);
CREATE INDEX idx_user_reviews_review_item ON user_reviews(review_item_id);

-- The review item open on the camera when the face matched. No foreign key,
-- as on detection_events: a match may be written before its item is.
ALTER TABLE face_matches ADD COLUMN review_item_id TEXT;
CREATE INDEX idx_face_matches_review_item ON face_matches(review_item_id, identity_id);

-- Rows from before: a label's score is the best of the detections reported
-- under the item, and a face match joins the item its camera had open then.
-- A camera has one item open at a time. `ended_at` is the last sighting, and
-- the item stayed open for `detection.review_gap` after it; SQL cannot read
-- the setting, so its default of 30 s stands in. Only whole seconds go
-- through the date function, which would round the fraction.
INSERT INTO review_item_labels (review_item_id, label, score)
SELECT DISTINCT r.id, j.value,
       (SELECT MAX(d.confidence) FROM detection_events d
        WHERE d.review_item_id = r.id AND d.label = j.value)
FROM review_items r, json_each(r.labels_json) j;

INSERT INTO review_item_zones (review_item_id, zone)
SELECT DISTINCT r.id, j.value
FROM review_items r, json_each(r.zones_json) j;

UPDATE face_matches SET review_item_id = (
    SELECT r.id FROM review_items r
    WHERE r.camera_id = face_matches.camera_id
      AND r.started_at <= face_matches.occurred_at
      AND (r.ended_at IS NULL
        OR strftime('%Y-%m-%dT%H:%M:%S', substr(r.ended_at, 1, 19), '+30 seconds')
           || substr(r.ended_at, 20) > face_matches.occurred_at)
    ORDER BY r.started_at DESC, r.id DESC
    LIMIT 1
);
