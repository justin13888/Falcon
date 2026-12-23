-- System-fault alerts (adr/0071). A rule names the triggers it answers to;
-- every rule there is answers to review items, as before. Its two
-- thresholds are when a camera counts as offline and when an off-site copy
-- counts as behind.
ALTER TABLE alert_rules ADD COLUMN triggers_json TEXT NOT NULL DEFAULT '["review_item"]';
ALTER TABLE alert_rules ADD COLUMN faults_follow_arming BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE alert_rules ADD COLUMN camera_offline_seconds INTEGER NOT NULL DEFAULT 30;
ALTER TABLE alert_rules ADD COLUMN replication_lag_seconds INTEGER NOT NULL DEFAULT 3600;

-- `trigger_kind` is NULL for a test notification. A user is told about one
-- occurrence of a fault once: the unique index is the dedup, and NULL keys
-- (review items and tests) never collide.
ALTER TABLE alert_notifications ADD COLUMN trigger_kind TEXT;
ALTER TABLE alert_notifications ADD COLUMN fault_key TEXT;
UPDATE alert_notifications SET trigger_kind = 'review_item' WHERE test = FALSE;
CREATE UNIQUE INDEX idx_alert_notifications_fault ON alert_notifications(user_id, fault_key);

-- Cooldown is kept for each trigger apart.
DROP INDEX idx_alert_notifications_cooldown;
CREATE INDEX idx_alert_notifications_cooldown
    ON alert_notifications(rule_id, trigger_kind, camera_id, created_at);
