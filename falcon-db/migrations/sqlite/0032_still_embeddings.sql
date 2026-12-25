-- CLIP embeddings of thumbnails (adr/0081), which events are searched by in
-- words. `model` is the SHA-256 of the image model that made one: only those
-- of one model can be compared. `embedding` is its little-endian f32s,
-- sealed under the camera's data key whenever the thumbnail is, or NULL for
-- a picture that does not decode, so that it is not tried again.
--
-- A row goes with its thumbnail's, and so with what it was made from.
CREATE TABLE still_embeddings (
    still_id  TEXT PRIMARY KEY,
    model     TEXT NOT NULL,
    embedding BLOB,
    FOREIGN KEY (still_id) REFERENCES stills(id) ON DELETE CASCADE
);

-- For the walk over every thumbnail, newest first, that a search and the
-- embedding worker each make.
CREATE INDEX idx_stills_thumbnail_time ON stills(started_at, id)
    WHERE kind = 'thumbnail';
