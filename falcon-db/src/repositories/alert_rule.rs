//! Alert rules (adr/0072): which review items a user is told about, and
//! when. Deleting the user deletes its rules.

use async_trait::async_trait;
use falcon_core::{AlertRule, AlertRuleId, QuietHours, UserId};
use tracing::instrument;

use super::alert_row::{count, from_json, id, invalid, to_json, ts};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "alert_rule";

/// The `alert_rules` columns, in the order `create` binds them.
macro_rules! columns {
    () => {
        "id, user_id, name, enabled, cameras_json, labels_json, zones_json, severities_json, \
         arming_modes_json, cooldown_seconds, quiet_start_minute, quiet_end_minute, \
         quiet_utc_offset_minutes, created_at, updated_at, camera_groups_json, triggers_json, \
         faults_follow_arming, camera_offline_seconds, replication_lag_seconds"
    };
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait AlertRuleRepo: Send + Sync + 'static {
    /// A user that does not exist is `NotFound`.
    async fn create(&self, rule: &AlertRule) -> Result<(), DbError>;
    async fn get(&self, id: AlertRuleId) -> Result<Option<AlertRule>, DbError>;
    /// `user`'s rules, oldest first.
    async fn list_for_user(&self, user: UserId) -> Result<Vec<AlertRule>, DbError>;
    /// Every enabled rule, of every user, oldest first.
    async fn list_enabled(&self) -> Result<Vec<AlertRule>, DbError>;
    /// Replace everything but the id, owner and creation time. A missing
    /// rule is `NotFound`.
    async fn update(&self, rule: &AlertRule) -> Result<(), DbError>;
    /// A missing rule is `NotFound`.
    async fn delete(&self, id: AlertRuleId) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxAlertRuleRepo {
    pool: Pool,
}

impl SqlxAlertRuleRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// The columns a rule's fields encode to, in `columns!` order after the
/// owner.
struct Encoded {
    triggers: String,
    cameras: String,
    camera_groups: String,
    labels: String,
    zones: String,
    severities: String,
    modes: String,
    quiet: [Option<i64>; 3],
}

fn encode(rule: &AlertRule) -> Result<Encoded, DbError> {
    Ok(Encoded {
        triggers: to_json(E, &rule.triggers)?,
        cameras: to_json(E, &rule.cameras)?,
        camera_groups: to_json(E, &rule.camera_groups)?,
        labels: to_json(E, &rule.labels)?,
        zones: to_json(E, &rule.zones)?,
        severities: to_json(E, &rule.severities)?,
        modes: to_json(E, &rule.arming_modes)?,
        quiet: match rule.quiet_hours {
            Some(q) => [
                Some(i64::from(q.start_minute)),
                Some(i64::from(q.end_minute)),
                Some(i64::from(q.utc_offset_minutes)),
            ],
            None => [None; 3],
        },
    })
}

#[async_trait]
impl AlertRuleRepo for SqlxAlertRuleRepo {
    #[instrument(skip(self, rule), fields(alert_rule_id = %rule.id))]
    async fn create(&self, rule: &AlertRule) -> Result<(), DbError> {
        let enc = encode(rule)?;
        let [qs, qe, qo] = enc.quiet;
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "INSERT INTO alert_rules (",
            columns!(),
            ") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                       $17, $18, $19, $20)"
        ))
        .bind(rule.id.to_string())
        .bind(rule.user_id.to_string())
        .bind(&rule.name)
        .bind(rule.enabled)
        .bind(&enc.cameras)
        .bind(&enc.labels)
        .bind(&enc.zones)
        .bind(&enc.severities)
        .bind(&enc.modes)
        .bind(i64::from(rule.cooldown_seconds))
        .bind(qs)
        .bind(qe)
        .bind(qo)
        .bind(SqlTimestamp(rule.created_at))
        .bind(SqlTimestamp(rule.updated_at))
        .bind(&enc.camera_groups)
        .bind(&enc.triggers)
        .bind(rule.faults_follow_arming)
        .bind(i64::from(rule.camera_offline_seconds))
        .bind(i64::from(rule.replication_lag_seconds))
        .execute(p)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.is_foreign_key_violation() => DbError::NotFound {
                entity: "user",
                id: rule.user_id.to_string(),
            },
            _ => DbError::Sqlx(e),
        })?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(alert_rule_id = %id))]
    async fn get(&self, id: AlertRuleId) -> Result<Option<AlertRule>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM alert_rules WHERE id = $1"
        ))
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_rule)
        .transpose())
    }

    #[instrument(skip(self), fields(user_id = %user))]
    async fn list_for_user(&self, user: UserId) -> Result<Vec<AlertRule>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM alert_rules WHERE user_id = $1 ORDER BY created_at, id"
        ))
        .bind(user.to_string())
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_rule)
        .collect())
    }

    #[instrument(skip(self))]
    async fn list_enabled(&self) -> Result<Vec<AlertRule>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM alert_rules WHERE enabled = TRUE ORDER BY created_at, id"
        ))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_rule)
        .collect())
    }

    #[instrument(skip(self, rule), fields(alert_rule_id = %rule.id))]
    async fn update(&self, rule: &AlertRule) -> Result<(), DbError> {
        let enc = encode(rule)?;
        let [qs, qe, qo] = enc.quiet;
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE alert_rules SET name = $1, enabled = $2, cameras_json = $3,
                    labels_json = $4, zones_json = $5, severities_json = $6,
                    arming_modes_json = $7, cooldown_seconds = $8, quiet_start_minute = $9,
                    quiet_end_minute = $10, quiet_utc_offset_minutes = $11, updated_at = $12,
                    camera_groups_json = $14, triggers_json = $15, faults_follow_arming = $16,
                    camera_offline_seconds = $17, replication_lag_seconds = $18
             WHERE id = $13"
        )
        .bind(&rule.name)
        .bind(rule.enabled)
        .bind(&enc.cameras)
        .bind(&enc.labels)
        .bind(&enc.zones)
        .bind(&enc.severities)
        .bind(&enc.modes)
        .bind(i64::from(rule.cooldown_seconds))
        .bind(qs)
        .bind(qe)
        .bind(qo)
        .bind(SqlTimestamp(rule.updated_at))
        .bind(rule.id.to_string())
        .bind(&enc.camera_groups)
        .bind(&enc.triggers)
        .bind(rule.faults_follow_arming)
        .bind(i64::from(rule.camera_offline_seconds))
        .bind(i64::from(rule.replication_lag_seconds))
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: E,
                id: rule.id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(alert_rule_id = %id))]
    async fn delete(&self, id: AlertRuleId) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM alert_rules WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: E,
                id: id.to_string(),
            });
        }
        Ok(())
    }
}

fn row_to_rule(row: &impl DbRow) -> Result<AlertRule, DbError> {
    let quiet: [Option<i64>; 3] = [
        row.column("quiet_start_minute")?,
        row.column("quiet_end_minute")?,
        row.column("quiet_utc_offset_minutes")?,
    ];
    let quiet_hours = match quiet {
        [Some(start), Some(end), Some(offset)] => Some(QuietHours {
            start_minute: u16::try_from(start).map_err(|e| invalid(E, "quiet_start_minute", e))?,
            end_minute: u16::try_from(end).map_err(|e| invalid(E, "quiet_end_minute", e))?,
            utc_offset_minutes: i32::try_from(offset)
                .map_err(|e| invalid(E, "quiet_utc_offset_minutes", e))?,
        }),
        _ => None,
    };
    Ok(AlertRule {
        id: id(E, row, "id")?,
        user_id: id(E, row, "user_id")?,
        name: row.column("name")?,
        enabled: row.column("enabled")?,
        triggers: from_json(E, row, "triggers_json")?,
        cameras: from_json(E, row, "cameras_json")?,
        camera_groups: from_json(E, row, "camera_groups_json")?,
        labels: from_json(E, row, "labels_json")?,
        zones: from_json(E, row, "zones_json")?,
        severities: from_json(E, row, "severities_json")?,
        arming_modes: from_json(E, row, "arming_modes_json")?,
        faults_follow_arming: row.column("faults_follow_arming")?,
        camera_offline_seconds: count(E, row, "camera_offline_seconds")?,
        replication_lag_seconds: count(E, row, "replication_lag_seconds")?,
        cooldown_seconds: count(E, row, "cooldown_seconds")?,
        quiet_hours,
        created_at: ts(row, "created_at")?,
        updated_at: ts(row, "updated_at")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use assert_matches::assert_matches;
    use falcon_core::{AlertTrigger, ArmingMode, CameraGroupId, CameraId, ReviewSeverity};
    use jiff::Timestamp;

    use super::*;
    use crate::repositories::user::{SqlxUserRepo, UserRepo, tests::user};
    use crate::testing::contract_tests;

    contract_tests!(
        create_get_update_delete_round_trip,
        lists_are_per_user_and_enabled_only,
        a_rule_needs_its_user_and_dies_with_it,
    );

    /// A rule the database stores at its own precision.
    pub(crate) fn rule(user: UserId) -> AlertRule {
        let now = Timestamp::from_second(Timestamp::now().as_second()).unwrap();
        AlertRule {
            id: AlertRuleId::new(),
            user_id: user,
            name: "porch people".into(),
            enabled: true,
            triggers: vec![AlertTrigger::ReviewItem, AlertTrigger::CameraOffline],
            cameras: vec![CameraId::new()],
            camera_groups: vec![CameraGroupId::new()],
            labels: vec!["person".into()],
            zones: vec!["porch".into()],
            severities: vec![ReviewSeverity::Alert],
            arming_modes: vec![ArmingMode::Home, ArmingMode::Away],
            faults_follow_arming: true,
            camera_offline_seconds: 45,
            replication_lag_seconds: 7200,
            cooldown_seconds: 60,
            quiet_hours: Some(QuietHours {
                start_minute: 22 * 60,
                end_minute: 7 * 60,
                utc_offset_minutes: -300,
            }),
            created_at: now,
            updated_at: now,
        }
    }

    pub(crate) async fn owner(pool: &Pool, name: &str) -> UserId {
        let u = user(name);
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        u.id
    }

    async fn create_get_update_delete_round_trip(pool: Pool) {
        let user = owner(&pool, "alice").await;
        let repo = SqlxAlertRuleRepo::new(pool);
        let mut r = rule(user);
        repo.create(&r).await.unwrap();
        assert_eq!(repo.get(r.id).await.unwrap(), Some(r.clone()));

        r.name = "anything".into();
        r.enabled = false;
        r.cameras.clear();
        r.labels.clear();
        r.zones.clear();
        r.severities = vec![ReviewSeverity::Alert, ReviewSeverity::Detection];
        r.triggers = AlertTrigger::ALL.to_vec();
        r.arming_modes = vec![ArmingMode::Away];
        r.faults_follow_arming = false;
        r.camera_offline_seconds = 10;
        r.replication_lag_seconds = 60;
        r.cooldown_seconds = 0;
        r.quiet_hours = None;
        repo.update(&r).await.unwrap();
        assert_eq!(repo.get(r.id).await.unwrap(), Some(r.clone()));

        repo.delete(r.id).await.unwrap();
        assert_eq!(repo.get(r.id).await.unwrap(), None);
        assert_matches!(repo.delete(r.id).await, Err(DbError::NotFound { .. }));
        assert_matches!(repo.update(&r).await, Err(DbError::NotFound { .. }));
    }

    async fn lists_are_per_user_and_enabled_only(pool: Pool) {
        let (alice, bob) = (owner(&pool, "alice").await, owner(&pool, "bob").await);
        let repo = SqlxAlertRuleRepo::new(pool);
        let a1 = rule(alice);
        let mut a2 = rule(alice);
        a2.enabled = false;
        let b1 = rule(bob);
        for r in [&a1, &a2, &b1] {
            repo.create(r).await.unwrap();
        }
        assert_eq!(
            repo.list_for_user(alice).await.unwrap(),
            vec![a1.clone(), a2]
        );
        assert_eq!(repo.list_enabled().await.unwrap(), vec![a1, b1]);
    }

    async fn a_rule_needs_its_user_and_dies_with_it(pool: Pool) {
        let repo = SqlxAlertRuleRepo::new(pool.clone());
        assert_matches!(
            repo.create(&rule(UserId::new())).await,
            Err(DbError::NotFound { entity: "user", .. })
        );
        let alice = owner(&pool, "alice").await;
        let r = rule(alice);
        repo.create(&r).await.unwrap();
        SqlxUserRepo::new(pool).delete(alice).await.unwrap();
        assert_eq!(repo.get(r.id).await.unwrap(), None);
    }
}
