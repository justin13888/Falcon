-- PostgreSQL twin of sqlite/0033_still_descriptions.sql (adr/0083). Storage
-- forms: 0001_init.sql.
CREATE TABLE still_descriptions (
    still_id    TEXT PRIMARY KEY,
    description BYTEA,
    FOREIGN KEY (still_id) REFERENCES stills(id) ON DELETE CASCADE
);
