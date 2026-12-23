-- PostgreSQL twin of sqlite/0025_review_search.sql: review search
-- (adr/0069).
CREATE TABLE review_item_labels (
    review_item_id TEXT COLLATE "C" NOT NULL,
    label          TEXT NOT NULL,
    score          REAL,
    PRIMARY KEY (review_item_id, label),
    FOREIGN KEY (review_item_id) REFERENCES review_items(id) ON DELETE CASCADE
);

CREATE TABLE review_item_zones (
    review_item_id TEXT COLLATE "C" NOT NULL,
    zone           TEXT NOT NULL,
    PRIMARY KEY (review_item_id, zone),
    FOREIGN KEY (review_item_id) REFERENCES review_items(id) ON DELETE CASCADE
);

CREATE TABLE user_reviews (
    user_id        TEXT NOT NULL,
    review_item_id TEXT COLLATE "C" NOT NULL,
    reviewed_at    TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (user_id, review_item_id),
    FOREIGN KEY (user_id)        REFERENCES users(id)        ON DELETE CASCADE,
    FOREIGN KEY (review_item_id) REFERENCES review_items(id) ON DELETE CASCADE
);
CREATE INDEX idx_user_reviews_review_item ON user_reviews(review_item_id);

-- COLLATE "C" as `review_items.id` is, so comparing the two uses the index.
ALTER TABLE face_matches ADD COLUMN review_item_id TEXT COLLATE "C";
CREATE INDEX idx_face_matches_review_item ON face_matches(review_item_id, identity_id);

INSERT INTO review_item_labels (review_item_id, label, score)
SELECT DISTINCT r.id, j.value,
       (SELECT MAX(d.confidence) FROM detection_events d
        WHERE d.review_item_id = r.id AND d.label = j.value)
FROM review_items r
CROSS JOIN LATERAL jsonb_array_elements_text(r.labels_json::jsonb) AS j(value);

INSERT INTO review_item_zones (review_item_id, zone)
SELECT DISTINCT r.id, j.value
FROM review_items r
CROSS JOIN LATERAL jsonb_array_elements_text(r.zones_json::jsonb) AS j(value);

UPDATE face_matches SET review_item_id = (
    SELECT r.id FROM review_items r
    WHERE r.camera_id = face_matches.camera_id
      AND r.started_at <= face_matches.occurred_at
      AND (r.ended_at IS NULL
        OR to_char(substr(r.ended_at, 1, 19)::timestamp + interval '30 seconds',
                   'YYYY-MM-DD"T"HH24:MI:SS')
           || substr(r.ended_at, 20) > face_matches.occurred_at)
    ORDER BY r.started_at DESC, r.id DESC
    LIMIT 1
);
