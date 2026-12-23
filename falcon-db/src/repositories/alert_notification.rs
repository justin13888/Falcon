//! Alert notifications (adr/0072): what each user was told, recorded with
//! the deliveries it owes, and the history cooldown is measured against.

use async_trait::async_trait;
use falcon_core::{
    AlertDelivery, AlertNotification, AlertNotificationId, AlertRuleId, AlertTrigger, CameraId,
    UserId,
};
use jiff::Timestamp;
use tracing::instrument;

use super::alert_row::{
    delivery_columns, notification_columns, row_to_delivery, row_to_notification, to_json,
};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;

const E: &str = "alert_notification";

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait AlertNotificationRepo: Send + Sync + 'static {
    /// Record `notification` with its `deliveries`, atomically. Returns
    /// `false`, writing nothing, when its user already has a notification
    /// for its review item or its fault. A user or channel that does not
    /// exist is `NotFound`.
    async fn record(
        &self,
        notification: &AlertNotification,
        deliveries: &[AlertDelivery],
    ) -> Result<bool, DbError>;
    async fn get(&self, id: AlertNotificationId) -> Result<Option<AlertNotification>, DbError>;
    /// `user`'s notifications, newest first.
    async fn list_for_user(
        &self,
        user: UserId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<AlertNotification>, DbError>;
    /// A notification's deliveries, oldest first.
    async fn deliveries(&self, id: AlertNotificationId) -> Result<Vec<AlertDelivery>, DbError>;
    /// When `rule` last notified of `trigger`, about `camera` or, when it
    /// is `None`, about anything.
    async fn last_notified(
        &self,
        rule: AlertRuleId,
        trigger: AlertTrigger,
        camera: Option<CameraId>,
    ) -> Result<Option<Timestamp>, DbError>;
    /// Delete notifications raised before `cutoff` with their deliveries.
    /// Returns how many notifications went.
    async fn prune_before(&self, cutoff: Timestamp) -> Result<u64, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxAlertNotificationRepo {
    pool: Pool,
}

impl SqlxAlertNotificationRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

/// A foreign key the write named is missing: its user or one of its
/// channels.
fn missing(e: sqlx::Error, entity: &'static str, id: String) -> DbError {
    match &e {
        sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
            DbError::NotFound { entity, id }
        }
        _ => DbError::Sqlx(e),
    }
}

#[async_trait]
impl AlertNotificationRepo for SqlxAlertNotificationRepo {
    #[instrument(skip_all, fields(alert_notification_id = %n.id, deliveries = deliveries.len()))]
    async fn record(
        &self,
        n: &AlertNotification,
        deliveries: &[AlertDelivery],
    ) -> Result<bool, DbError> {
        let labels = to_json(E, &n.labels)?;
        let zones = to_json(E, &n.zones)?;
        Ok(on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            let inserted = sqlx::query(concat!(
                "INSERT INTO alert_notifications (",
                notification_columns!(),
                ") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
                 ON CONFLICT DO NOTHING"
            ))
            .bind(n.id.to_string())
            .bind(n.user_id.to_string())
            .bind(n.rule_id.map(|id| id.to_string()))
            .bind(n.camera_id.map(|id| id.to_string()))
            .bind(n.review_item_id.map(|id| id.to_string()))
            .bind(&n.title)
            .bind(&n.body)
            .bind(&labels)
            .bind(&zones)
            .bind(n.quiet)
            .bind(n.test)
            .bind(SqlTimestamp(n.created_at))
            .bind(n.trigger.map(AlertTrigger::as_str))
            .bind(n.fault_key.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(|e| missing(e, "user", n.user_id.to_string()))?
            .rows_affected()
                > 0;
            if inserted {
                for d in deliveries {
                    sqlx::query(concat!(
                        "INSERT INTO alert_deliveries (",
                        delivery_columns!(),
                        ") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"
                    ))
                    .bind(d.id.to_string())
                    .bind(d.notification_id.to_string())
                    .bind(d.channel_id.to_string())
                    .bind(d.state.as_str())
                    .bind(i64::from(d.attempts))
                    .bind(SqlTimestamp(d.next_attempt_at))
                    .bind(d.last_error.as_deref())
                    .bind(SqlTimestamp(d.created_at))
                    .bind(d.delivered_at.map(SqlTimestamp))
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| missing(e, "alert_channel", d.channel_id.to_string()))?;
                }
                tx.commit().await?;
            }
            inserted
        }))
    }

    #[instrument(skip(self), fields(alert_notification_id = %id))]
    async fn get(&self, id: AlertNotificationId) -> Result<Option<AlertNotification>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            notification_columns!(),
            " FROM alert_notifications WHERE id = $1"
        ))
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_notification)
        .transpose())
    }

    #[instrument(skip(self), fields(user_id = %user))]
    async fn list_for_user(
        &self,
        user: UserId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<AlertNotification>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            notification_columns!(),
            " FROM alert_notifications WHERE user_id = $1
              ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3"
        ))
        .bind(user.to_string())
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_notification)
        .collect())
    }

    #[instrument(skip(self), fields(alert_notification_id = %id))]
    async fn deliveries(&self, id: AlertNotificationId) -> Result<Vec<AlertDelivery>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            delivery_columns!(),
            " FROM alert_deliveries WHERE notification_id = $1 ORDER BY created_at, id"
        ))
        .bind(id.to_string())
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_delivery)
        .collect())
    }

    #[instrument(skip(self), fields(alert_rule_id = %rule))]
    async fn last_notified(
        &self,
        rule: AlertRuleId,
        trigger: AlertTrigger,
        camera: Option<CameraId>,
    ) -> Result<Option<Timestamp>, DbError> {
        let sql = match camera {
            Some(_) => {
                "SELECT MAX(created_at) FROM alert_notifications
                 WHERE rule_id = $1 AND trigger_kind = $2 AND camera_id = $3"
            }
            // Bound all the same, so both have the same parameters.
            None => {
                "SELECT MAX(created_at) FROM alert_notifications
                 WHERE rule_id = $1 AND trigger_kind = $2 AND CAST($3 AS TEXT) IS NULL"
            }
        };
        let last: Option<SqlTimestamp> = on_pool!(self.pool, |p| sqlx::query_scalar(sql)
            .bind(rule.to_string())
            .bind(trigger.as_str())
            .bind(camera.map(|c| c.to_string()))
            .fetch_one(p)
            .await?);
        Ok(last.map(|t| t.0))
    }

    #[instrument(skip(self))]
    async fn prune_before(&self, cutoff: Timestamp) -> Result<u64, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM alert_notifications WHERE created_at < $1"
        )
        .bind(SqlTimestamp(cutoff))
        .execute(p)
        .await?
        .rows_affected()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use assert_matches::assert_matches;
    use falcon_core::{
        AlertChannelId, AlertChannelKind, AlertDeliveryId, DeliveryState, ReviewItemId,
    };
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::alert_channel::tests::channel;
    use crate::repositories::alert_channel::{AlertChannelRepo, SqlxAlertChannelRepo};
    use crate::repositories::alert_rule::tests::owner;
    use crate::testing::contract_tests;

    contract_tests!(
        record_round_trips_with_its_deliveries,
        a_user_is_told_about_a_review_item_once,
        a_user_is_told_about_a_fault_once,
        a_missing_channel_writes_nothing,
        last_notified_is_per_rule_trigger_and_camera,
        lists_newest_first_and_prunes_with_deliveries,
    );

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + second).unwrap()
    }

    pub(crate) fn notification(user: UserId, created_at: Timestamp) -> AlertNotification {
        AlertNotification {
            id: AlertNotificationId::new(),
            user_id: user,
            rule_id: Some(AlertRuleId::new()),
            trigger: Some(AlertTrigger::ReviewItem),
            camera_id: Some(CameraId::new()),
            review_item_id: Some(ReviewItemId::new()),
            fault_key: None,
            title: "Person detected".into(),
            body: "Front door, in porch".into(),
            labels: vec!["person".into()],
            zones: vec!["porch".into()],
            quiet: false,
            test: false,
            created_at,
        }
    }

    pub(crate) fn delivery(n: &AlertNotification, channel: AlertChannelId) -> AlertDelivery {
        AlertDelivery {
            id: AlertDeliveryId::new(),
            notification_id: n.id,
            channel_id: channel,
            state: DeliveryState::Pending,
            attempts: 0,
            next_attempt_at: n.created_at,
            last_error: None,
            created_at: n.created_at,
            delivered_at: None,
        }
    }

    async fn record_round_trips_with_its_deliveries(pool: Pool) {
        let alice = owner(&pool, "alice").await;
        let c = channel(alice, AlertChannelKind::Webhook);
        SqlxAlertChannelRepo::new(pool.clone())
            .create(&c)
            .await
            .unwrap();
        let repo = SqlxAlertNotificationRepo::new(pool);
        let n = notification(alice, at(0));
        let d = delivery(&n, c.id);
        assert!(repo.record(&n, std::slice::from_ref(&d)).await.unwrap());
        assert_eq!(repo.get(n.id).await.unwrap(), Some(n.clone()));
        assert_eq!(repo.deliveries(n.id).await.unwrap(), vec![d]);
    }

    /// The second notification for the same user and review item writes
    /// nothing, neither row nor deliveries; another user, or a test
    /// notification with no item, is not a duplicate.
    async fn a_user_is_told_about_a_review_item_once(pool: Pool) {
        let (alice, bob) = (owner(&pool, "alice").await, owner(&pool, "bob").await);
        let c = channel(alice, AlertChannelKind::Webhook);
        SqlxAlertChannelRepo::new(pool.clone())
            .create(&c)
            .await
            .unwrap();
        let repo = SqlxAlertNotificationRepo::new(pool);
        let first = notification(alice, at(0));
        assert!(repo.record(&first, &[]).await.unwrap());
        let again = AlertNotification {
            id: AlertNotificationId::new(),
            ..first.clone()
        };
        assert!(
            !repo
                .record(&again, &[delivery(&again, c.id)])
                .await
                .unwrap()
        );
        assert_eq!(repo.get(again.id).await.unwrap(), None);
        assert!(repo.deliveries(again.id).await.unwrap().is_empty());

        let for_bob = AlertNotification {
            id: AlertNotificationId::new(),
            user_id: bob,
            ..first.clone()
        };
        assert!(repo.record(&for_bob, &[]).await.unwrap());
        for _ in 0..2 {
            let test = AlertNotification {
                trigger: None,
                review_item_id: None,
                test: true,
                ..notification(alice, at(1))
            };
            assert!(repo.record(&test, &[]).await.unwrap());
        }
    }

    /// A fault round-trips with its key, is told to each user once, and is
    /// no duplicate of its next occurrence.
    async fn a_user_is_told_about_a_fault_once(pool: Pool) {
        let (alice, bob) = (owner(&pool, "alice").await, owner(&pool, "bob").await);
        let repo = SqlxAlertNotificationRepo::new(pool);
        let fault = |user, key: &str| AlertNotification {
            trigger: Some(AlertTrigger::StorageFailure),
            camera_id: None,
            review_item_id: None,
            fault_key: Some(key.into()),
            ..notification(user, at(0))
        };
        let first = fault(alice, "storage_failure:a:1");
        assert!(repo.record(&first, &[]).await.unwrap());
        assert_eq!(repo.get(first.id).await.unwrap(), Some(first));
        let again = fault(alice, "storage_failure:a:1");
        assert!(!repo.record(&again, &[]).await.unwrap());
        for other in [
            fault(bob, "storage_failure:a:1"),
            fault(alice, "storage_failure:a:2"),
        ] {
            assert!(repo.record(&other, &[]).await.unwrap());
        }
    }

    async fn a_missing_channel_writes_nothing(pool: Pool) {
        let alice = owner(&pool, "alice").await;
        let repo = SqlxAlertNotificationRepo::new(pool);
        let n = notification(alice, at(0));
        assert_matches!(
            repo.record(&n, &[delivery(&n, AlertChannelId::new())])
                .await,
            Err(DbError::NotFound {
                entity: "alert_channel",
                ..
            })
        );
        assert_eq!(repo.get(n.id).await.unwrap(), None);
        assert_matches!(
            repo.record(&notification(UserId::new(), at(0)), &[]).await,
            Err(DbError::NotFound { entity: "user", .. })
        );
    }

    async fn last_notified_is_per_rule_trigger_and_camera(pool: Pool) {
        const ITEM: AlertTrigger = AlertTrigger::ReviewItem;
        let alice = owner(&pool, "alice").await;
        let repo = SqlxAlertNotificationRepo::new(pool);
        let first = notification(alice, at(0));
        let (rule, camera) = (first.rule_id.unwrap(), first.camera_id);
        assert_eq!(repo.last_notified(rule, ITEM, camera).await.unwrap(), None);
        repo.record(&first, &[]).await.unwrap();
        let later = AlertNotification {
            id: AlertNotificationId::new(),
            review_item_id: Some(ReviewItemId::new()),
            created_at: at(90),
            ..first.clone()
        };
        repo.record(&later, &[]).await.unwrap();
        let elsewhere = AlertNotification {
            id: AlertNotificationId::new(),
            review_item_id: Some(ReviewItemId::new()),
            camera_id: Some(CameraId::new()),
            created_at: at(500),
            ..first.clone()
        };
        repo.record(&elsewhere, &[]).await.unwrap();
        let offline = AlertNotification {
            id: AlertNotificationId::new(),
            trigger: Some(AlertTrigger::CameraOffline),
            review_item_id: None,
            fault_key: Some("camera_offline".into()),
            created_at: at(700),
            ..first
        };
        repo.record(&offline, &[]).await.unwrap();
        for (trigger, camera, want) in [
            (ITEM, camera, Some(at(90))),
            (ITEM, None, Some(at(500))),
            (AlertTrigger::CameraOffline, camera, Some(at(700))),
            (AlertTrigger::CameraOnline, None, None),
        ] {
            assert_eq!(
                repo.last_notified(rule, trigger, camera).await.unwrap(),
                want,
                "{trigger:?} {camera:?}"
            );
        }
        assert_eq!(
            repo.last_notified(AlertRuleId::new(), ITEM, camera)
                .await
                .unwrap(),
            None
        );
    }

    async fn lists_newest_first_and_prunes_with_deliveries(pool: Pool) {
        let alice = owner(&pool, "alice").await;
        let c = channel(alice, AlertChannelKind::UnifiedPush);
        SqlxAlertChannelRepo::new(pool.clone())
            .create(&c)
            .await
            .unwrap();
        let repo = SqlxAlertNotificationRepo::new(pool);
        let old = notification(alice, at(0));
        let new = notification(alice, at(0) + SignedDuration::from_hours(48));
        repo.record(&old, &[delivery(&old, c.id)]).await.unwrap();
        repo.record(&new, &[delivery(&new, c.id)]).await.unwrap();
        assert_eq!(
            repo.list_for_user(alice, 10, 0).await.unwrap(),
            vec![new.clone(), old.clone()]
        );
        assert_eq!(
            repo.list_for_user(alice, 1, 1).await.unwrap(),
            vec![old.clone()]
        );
        assert_eq!(repo.prune_before(at(1)).await.unwrap(), 1);
        assert_eq!(repo.get(old.id).await.unwrap(), None);
        assert!(repo.deliveries(old.id).await.unwrap().is_empty());
        assert_eq!(repo.deliveries(new.id).await.unwrap().len(), 1);
    }
}
