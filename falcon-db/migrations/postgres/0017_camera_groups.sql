-- PostgreSQL twin of sqlite/0017_camera_groups.sql (adr/0049). Storage
-- forms: 0001_init.sql. `name` and the timestamps are COLLATE "C" because
-- lists order by them byte by byte, as on SQLite (adr/0037).
CREATE TABLE camera_groups (
    id         TEXT PRIMARY KEY,
    name       TEXT COLLATE "C" NOT NULL UNIQUE,
    position   BIGINT NOT NULL,
    created_at TEXT COLLATE "C" NOT NULL,
    updated_at TEXT COLLATE "C" NOT NULL
);

CREATE TABLE camera_group_members (
    group_id  TEXT NOT NULL,
    camera_id TEXT NOT NULL,
    position  BIGINT NOT NULL,
    PRIMARY KEY (group_id, camera_id),
    FOREIGN KEY (group_id)  REFERENCES camera_groups(id) ON DELETE CASCADE,
    FOREIGN KEY (camera_id) REFERENCES cameras(id)       ON DELETE CASCADE
);
CREATE INDEX idx_camera_group_members_camera ON camera_group_members(camera_id);

CREATE TABLE camera_group_grants (
    user_id    TEXT NOT NULL,
    group_id   TEXT NOT NULL,
    created_at TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY (user_id, group_id),
    FOREIGN KEY (user_id)  REFERENCES users(id)         ON DELETE CASCADE,
    FOREIGN KEY (group_id) REFERENCES camera_groups(id) ON DELETE CASCADE
);
CREATE INDEX idx_camera_group_grants_group ON camera_group_grants(group_id);

ALTER TABLE alert_rules ADD COLUMN camera_groups_json TEXT NOT NULL DEFAULT '[]';
