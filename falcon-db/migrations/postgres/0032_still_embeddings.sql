-- PostgreSQL twin of sqlite/0032_still_embeddings.sql (adr/0081). Storage
-- forms: 0001_init.sql.
CREATE TABLE still_embeddings (
    still_id  TEXT PRIMARY KEY,
    model     TEXT NOT NULL,
    embedding BYTEA,
    FOREIGN KEY (still_id) REFERENCES stills(id) ON DELETE CASCADE
);

CREATE INDEX idx_stills_thumbnail_time ON stills(started_at, id)
    WHERE kind = 'thumbnail';
