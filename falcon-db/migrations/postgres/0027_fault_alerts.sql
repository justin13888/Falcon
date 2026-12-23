-- PostgreSQL twin of sqlite/0027_fault_alerts.sql (adr/0071). Storage
-- forms: 0001_init.sql.
ALTER TABLE alert_rules ADD COLUMN triggers_json TEXT NOT NULL DEFAULT '["review_item"]';
ALTER TABLE alert_rules ADD COLUMN faults_follow_arming BOOLEAN NOT NULL DEFAULT FALSE;
ALTER TABLE alert_rules ADD COLUMN camera_offline_seconds BIGINT NOT NULL DEFAULT 30;
ALTER TABLE alert_rules ADD COLUMN replication_lag_seconds BIGINT NOT NULL DEFAULT 3600;

ALTER TABLE alert_notifications ADD COLUMN trigger_kind TEXT;
ALTER TABLE alert_notifications ADD COLUMN fault_key TEXT;
UPDATE alert_notifications SET trigger_kind = 'review_item' WHERE test = FALSE;
CREATE UNIQUE INDEX idx_alert_notifications_fault ON alert_notifications(user_id, fault_key);

DROP INDEX idx_alert_notifications_cooldown;
CREATE INDEX idx_alert_notifications_cooldown
    ON alert_notifications(rule_id, trigger_kind, camera_id, created_at);
