-- PostgreSQL twin of sqlite/0014_alerts.sql (adr/0043). Storage forms:
-- 0001_init.sql. Timestamps are COLLATE "C" because the outbox and the
-- lists order and compare them byte by byte, as on SQLite (adr/0037).
CREATE TABLE alert_rules (
    id                      TEXT COLLATE "C" PRIMARY KEY,
    user_id                 TEXT NOT NULL,
    name                    TEXT NOT NULL,
    enabled                 BOOLEAN NOT NULL,
    cameras_json            TEXT NOT NULL,
    labels_json             TEXT NOT NULL,
    zones_json              TEXT NOT NULL,
    severities_json         TEXT NOT NULL,
    arming_modes_json       TEXT NOT NULL,
    cooldown_seconds        BIGINT NOT NULL,
    quiet_start_minute      BIGINT,
    quiet_end_minute        BIGINT,
    quiet_utc_offset_minutes BIGINT,
    created_at              TEXT COLLATE "C" NOT NULL,
    updated_at              TEXT COLLATE "C" NOT NULL,
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX idx_alert_rules_user ON alert_rules(user_id, created_at);

CREATE TABLE alert_channels (
    id         TEXT COLLATE "C" PRIMARY KEY,
    user_id    TEXT NOT NULL,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL,                    -- webhook|unified_push
    url        TEXT NOT NULL,
    secret     TEXT,
    created_at TEXT COLLATE "C" NOT NULL,
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX idx_alert_channels_user ON alert_channels(user_id, created_at);

CREATE TABLE alert_arming (
    id                 BIGINT PRIMARY KEY CHECK (id = 1),
    mode               TEXT NOT NULL,            -- home|away|off
    set_at             TEXT COLLATE "C" NOT NULL,
    utc_offset_minutes BIGINT NOT NULL,
    schedule_json      TEXT NOT NULL
);

CREATE TABLE alert_notifications (
    id             TEXT COLLATE "C" PRIMARY KEY,
    user_id        TEXT NOT NULL,
    rule_id        TEXT,
    camera_id      TEXT,
    review_item_id TEXT,
    title          TEXT NOT NULL,
    body           TEXT NOT NULL,
    labels_json    TEXT NOT NULL,
    zones_json     TEXT NOT NULL,
    quiet          BOOLEAN NOT NULL,
    test           BOOLEAN NOT NULL,
    created_at     TEXT COLLATE "C" NOT NULL,
    UNIQUE (user_id, review_item_id),
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX idx_alert_notifications_user ON alert_notifications(user_id, created_at);
CREATE INDEX idx_alert_notifications_cooldown
    ON alert_notifications(rule_id, camera_id, created_at);
CREATE INDEX idx_alert_notifications_time ON alert_notifications(created_at);

CREATE TABLE alert_deliveries (
    id              TEXT COLLATE "C" PRIMARY KEY,
    notification_id TEXT NOT NULL,
    channel_id      TEXT NOT NULL,
    state           TEXT NOT NULL,               -- pending|delivered|failed
    attempts        BIGINT NOT NULL,
    next_attempt_at TEXT COLLATE "C" NOT NULL,
    last_error      TEXT,
    created_at      TEXT COLLATE "C" NOT NULL,
    delivered_at    TEXT COLLATE "C",
    FOREIGN KEY (notification_id) REFERENCES alert_notifications(id) ON DELETE CASCADE,
    FOREIGN KEY (channel_id) REFERENCES alert_channels(id) ON DELETE CASCADE
);
CREATE INDEX idx_alert_deliveries_due ON alert_deliveries(state, next_attempt_at);
CREATE INDEX idx_alert_deliveries_notification ON alert_deliveries(notification_id);
CREATE INDEX idx_alert_deliveries_channel ON alert_deliveries(channel_id);
