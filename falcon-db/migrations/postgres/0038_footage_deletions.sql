-- PostgreSQL twin of sqlite/0038_footage_deletions.sql (adr/0095). Storage
-- forms: 0001_init.sql.
CREATE TABLE footage_deletions (
    camera_id  TEXT NOT NULL,
    hour       BIGINT NOT NULL,
    reason     TEXT COLLATE "C" NOT NULL,
    started_at TEXT COLLATE "C" NOT NULL,
    ended_at   TEXT COLLATE "C" NOT NULL,
    chunks     BIGINT NOT NULL,
    size_bytes BIGINT NOT NULL,
    deleted_at TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (camera_id, hour, reason)
);
