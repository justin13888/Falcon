-- What a thumbnail shows, in a sentence (adr/0083). `description` is UTF-8,
-- sealed under the camera's data key whenever the thumbnail is, or NULL for
-- a picture there is nothing to say of, so that it is not tried again.
--
-- A row goes with its thumbnail's, and so with what it was made from.
CREATE TABLE still_descriptions (
    still_id    TEXT PRIMARY KEY,
    description BLOB,
    FOREIGN KEY (still_id) REFERENCES stills(id) ON DELETE CASCADE
);
