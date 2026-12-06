-- Alerting (adr/0004, adr/0043): each user's rules and delivery channels,
-- the household's arming, the notifications rules raised and the delivery
-- outbox that sends them.
--
-- A rule's list filters are JSON arrays; an empty one matches everything.
-- Its quiet hours are three nullable columns, all set or all NULL. Times of
-- day are minutes after local midnight at a fixed UTC offset.
CREATE TABLE alert_rules (
    id                      TEXT PRIMARY KEY,
    user_id                 TEXT NOT NULL,
    name                    TEXT NOT NULL,
    enabled                 BOOLEAN NOT NULL,
    cameras_json            TEXT NOT NULL,
    labels_json             TEXT NOT NULL,
    zones_json              TEXT NOT NULL,
    severities_json         TEXT NOT NULL,
    arming_modes_json       TEXT NOT NULL,
    cooldown_seconds        INTEGER NOT NULL,
    quiet_start_minute      INTEGER,
    quiet_end_minute        INTEGER,
    quiet_utc_offset_minutes INTEGER,
    created_at              TEXT NOT NULL,
    updated_at              TEXT NOT NULL,
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX idx_alert_rules_user ON alert_rules(user_id, created_at);

-- A webhook's `secret` is its HMAC key, stored as written because signing
-- needs the key itself. NULL for UnifiedPush.
CREATE TABLE alert_channels (
    id         TEXT PRIMARY KEY,
    user_id    TEXT NOT NULL,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL,                    -- webhook|unified_push
    url        TEXT NOT NULL,
    secret     TEXT,
    created_at TEXT NOT NULL,
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX idx_alert_channels_user ON alert_channels(user_id, created_at);

-- One row, written the first time anyone arms or schedules.
CREATE TABLE alert_arming (
    id                 INTEGER PRIMARY KEY CHECK (id = 1),
    mode               TEXT NOT NULL,            -- home|away|off
    set_at             TEXT NOT NULL,
    utc_offset_minutes INTEGER NOT NULL,
    schedule_json      TEXT NOT NULL
);

-- A user is told about a review item once: UNIQUE (user_id,
-- review_item_id) is the dedup, and NULL items (test notifications) never
-- collide. `rule_id` has no foreign key, so deleting a rule keeps what it
-- raised.
CREATE TABLE alert_notifications (
    id             TEXT PRIMARY KEY,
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
    created_at     TEXT NOT NULL,
    UNIQUE (user_id, review_item_id),
    FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
);
CREATE INDEX idx_alert_notifications_user ON alert_notifications(user_id, created_at);
CREATE INDEX idx_alert_notifications_cooldown
    ON alert_notifications(rule_id, camera_id, created_at);
CREATE INDEX idx_alert_notifications_time ON alert_notifications(created_at);

-- The outbox: one row per notification and channel, retried until it is
-- delivered or out of attempts.
CREATE TABLE alert_deliveries (
    id              TEXT PRIMARY KEY,
    notification_id TEXT NOT NULL,
    channel_id      TEXT NOT NULL,
    state           TEXT NOT NULL,               -- pending|delivered|failed
    attempts        INTEGER NOT NULL,
    next_attempt_at TEXT NOT NULL,
    last_error      TEXT,
    created_at      TEXT NOT NULL,
    delivered_at    TEXT,
    FOREIGN KEY (notification_id) REFERENCES alert_notifications(id) ON DELETE CASCADE,
    FOREIGN KEY (channel_id) REFERENCES alert_channels(id) ON DELETE CASCADE
);
CREATE INDEX idx_alert_deliveries_due ON alert_deliveries(state, next_attempt_at);
CREATE INDEX idx_alert_deliveries_notification ON alert_deliveries(notification_id);
CREATE INDEX idx_alert_deliveries_channel ON alert_deliveries(channel_id);
