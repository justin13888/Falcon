-- Camera groups (adr/0049): a named, ordered set of cameras for the live
-- grid, the review and event filters, alert rules and grants. A camera may
-- belong to several groups.
--
-- `position` orders the groups and, within a group, its cameras; ties
-- fall back to the name or the camera id. Deleting a camera drops its
-- memberships; deleting a group drops its memberships and grants.
CREATE TABLE camera_groups (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    position   INTEGER NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE camera_group_members (
    group_id  TEXT NOT NULL,
    camera_id TEXT NOT NULL,
    position  INTEGER NOT NULL,
    PRIMARY KEY (group_id, camera_id),
    FOREIGN KEY (group_id)  REFERENCES camera_groups(id) ON DELETE CASCADE,
    FOREIGN KEY (camera_id) REFERENCES cameras(id)       ON DELETE CASCADE
);
CREATE INDEX idx_camera_group_members_camera ON camera_group_members(camera_id);

-- A grant on a group: the account sees the group's members as they are at
-- each check, never a copy taken when the grant was made.
CREATE TABLE camera_group_grants (
    user_id    TEXT NOT NULL,
    group_id   TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (user_id, group_id),
    FOREIGN KEY (user_id)  REFERENCES users(id)         ON DELETE CASCADE,
    FOREIGN KEY (group_id) REFERENCES camera_groups(id) ON DELETE CASCADE
);
CREATE INDEX idx_camera_group_grants_group ON camera_group_grants(group_id);

-- An alert rule's camera groups, a JSON array of group ids beside
-- `cameras_json`: the item's camera passes when it is named there or is a
-- current member of a group named here. A deleted group matches nothing.
ALTER TABLE alert_rules ADD COLUMN camera_groups_json TEXT NOT NULL DEFAULT '[]';
