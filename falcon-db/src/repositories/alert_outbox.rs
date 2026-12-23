//! The alert delivery outbox (adr/0071): pending deliveries, claimed by a
//! lease so that of several workers one attempts each, and their outcomes.

use async_trait::async_trait;
use falcon_core::{AlertDeliveryId, DueDelivery};
use jiff::Timestamp;
use tracing::instrument;

use super::alert_channel::{AlertChannelRepo, SqlxAlertChannelRepo};
use super::alert_notification::{AlertNotificationRepo, SqlxAlertNotificationRepo};
use super::alert_row::{delivery_columns, row_to_delivery};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait AlertOutboxRepo: Send + Sync + 'static {
    /// Up to `limit` pending deliveries whose next attempt is at or before
    /// `now`, each with its channel and notification: rules' notifications
    /// before test ones, then earliest first.
    async fn due(&self, now: Timestamp, limit: u32) -> Result<Vec<DueDelivery>, DbError>;
    /// Move `id`'s next attempt to `lease_until` if it is pending and its
    /// next attempt is still `seen`. Returns whether it moved.
    async fn claim(
        &self,
        id: AlertDeliveryId,
        seen: Timestamp,
        lease_until: Timestamp,
    ) -> Result<bool, DbError>;
    /// Mark `id` delivered at `at` after `attempts` attempts.
    async fn delivered(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        at: Timestamp,
    ) -> Result<(), DbError>;
    /// Record a failed attempt: pending again at `retry_at`, or failed for
    /// good when it is `None`.
    async fn failed(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        retry_at: Option<Timestamp>,
        error: &str,
    ) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxAlertOutboxRepo {
    pool: Pool,
    channels: SqlxAlertChannelRepo,
    notifications: SqlxAlertNotificationRepo,
}

impl SqlxAlertOutboxRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self {
            channels: SqlxAlertChannelRepo::new(pool.clone()),
            notifications: SqlxAlertNotificationRepo::new(pool.clone()),
            pool,
        }
    }
}

#[async_trait]
impl AlertOutboxRepo for SqlxAlertOutboxRepo {
    #[instrument(skip(self))]
    async fn due(&self, now: Timestamp, limit: u32) -> Result<Vec<DueDelivery>, DbError> {
        let rows = on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            delivery_columns!(),
            " FROM alert_deliveries WHERE state = 'pending' AND next_attempt_at <= $1
              ORDER BY (SELECT n.test FROM alert_notifications n
                        WHERE n.id = alert_deliveries.notification_id),
                       next_attempt_at, id
              LIMIT $2"
        ))
        .bind(SqlTimestamp(now))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_delivery)
        .collect::<Result<Vec<_>, _>>())?;
        let mut due = Vec::with_capacity(rows.len());
        for delivery in rows {
            // A channel or notification deleted since the read took its
            // deliveries with it; there is nothing left to send.
            let Some(channel) = self.channels.get(delivery.channel_id).await? else {
                continue;
            };
            let Some(notification) = self.notifications.get(delivery.notification_id).await? else {
                continue;
            };
            due.push(DueDelivery {
                delivery,
                channel,
                notification,
            });
        }
        Ok(due)
    }

    #[instrument(skip(self), fields(alert_delivery_id = %id))]
    async fn claim(
        &self,
        id: AlertDeliveryId,
        seen: Timestamp,
        lease_until: Timestamp,
    ) -> Result<bool, DbError> {
        let moved = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE alert_deliveries SET next_attempt_at = $1
             WHERE id = $2 AND state = 'pending' AND next_attempt_at = $3"
        )
        .bind(SqlTimestamp(lease_until))
        .bind(id.to_string())
        .bind(SqlTimestamp(seen))
        .execute(p)
        .await?
        .rows_affected());
        Ok(moved == 1)
    }

    #[instrument(skip(self), fields(alert_delivery_id = %id))]
    async fn delivered(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "UPDATE alert_deliveries
             SET state = 'delivered', attempts = $1, delivered_at = $2, last_error = NULL
             WHERE id = $3"
        )
        .bind(i64::from(attempts))
        .bind(SqlTimestamp(at))
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self, error), fields(alert_delivery_id = %id, retry = retry_at.is_some()))]
    async fn failed(
        &self,
        id: AlertDeliveryId,
        attempts: u32,
        retry_at: Option<Timestamp>,
        error: &str,
    ) -> Result<(), DbError> {
        on_pool!(self.pool, |p| match retry_at {
            Some(retry_at) => sqlx::query(
                "UPDATE alert_deliveries
                 SET attempts = $1, next_attempt_at = $2, last_error = $3
                 WHERE id = $4"
            )
            .bind(i64::from(attempts))
            .bind(SqlTimestamp(retry_at))
            .bind(error)
            .bind(id.to_string())
            .execute(p)
            .await?
            .rows_affected(),
            None => sqlx::query(
                "UPDATE alert_deliveries SET state = 'failed', attempts = $1, last_error = $2
                 WHERE id = $3"
            )
            .bind(i64::from(attempts))
            .bind(error)
            .bind(id.to_string())
            .execute(p)
            .await?
            .rows_affected(),
        });
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use falcon_core::{AlertChannelKind, AlertNotification, DeliveryState};
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::alert_channel::tests::channel;
    use crate::repositories::alert_notification::tests::{delivery, notification};
    use crate::repositories::alert_rule::tests::owner;
    use crate::testing::contract_tests;

    contract_tests!(
        due_lists_pending_deliveries_whose_time_came,
        one_of_two_claims_wins,
        outcomes_settle_or_reschedule,
        rule_deliveries_come_before_test_deliveries,
        deleting_a_channel_drops_what_it_was_owed,
    );

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + second).unwrap()
    }

    /// A notification at `at(0)` owing one delivery to a fresh channel.
    async fn owed(pool: &Pool) -> DueDelivery {
        let alice = owner(pool, "alice").await;
        let c = channel(alice, AlertChannelKind::Webhook);
        SqlxAlertChannelRepo::new(pool.clone())
            .create(&c)
            .await
            .unwrap();
        let n = notification(alice, at(0));
        let d = delivery(&n, c.id);
        SqlxAlertNotificationRepo::new(pool.clone())
            .record(&n, std::slice::from_ref(&d))
            .await
            .unwrap();
        DueDelivery {
            delivery: d,
            channel: c,
            notification: n,
        }
    }

    async fn due_lists_pending_deliveries_whose_time_came(pool: Pool) {
        let owed = owed(&pool).await;
        let repo = SqlxAlertOutboxRepo::new(pool);
        assert!(repo.due(at(-1), 10).await.unwrap().is_empty());
        assert_eq!(repo.due(at(0), 10).await.unwrap(), vec![owed.clone()]);
        repo.delivered(owed.delivery.id, 1, at(1)).await.unwrap();
        assert!(repo.due(at(100), 10).await.unwrap().is_empty());
    }

    /// Two workers that both read the delivery due race to claim it; the
    /// lease moves its next attempt, so exactly one wins and it is no
    /// longer due until the lease ends.
    async fn one_of_two_claims_wins(pool: Pool) {
        let owed = owed(&pool).await;
        let repo = SqlxAlertOutboxRepo::new(pool);
        let seen = owed.delivery.next_attempt_at;
        let lease = at(60);
        assert!(repo.claim(owed.delivery.id, seen, lease).await.unwrap());
        assert!(!repo.claim(owed.delivery.id, seen, lease).await.unwrap());
        assert!(repo.due(at(59), 10).await.unwrap().is_empty());
        assert_eq!(repo.due(at(60), 10).await.unwrap().len(), 1);
    }

    async fn outcomes_settle_or_reschedule(pool: Pool) {
        let owed = owed(&pool).await;
        let id = owed.delivery.id;
        let repo = SqlxAlertOutboxRepo::new(pool.clone());
        let notifications = SqlxAlertNotificationRepo::new(pool);
        let retry = at(0) + SignedDuration::from_secs(10);
        repo.failed(id, 1, Some(retry), "503").await.unwrap();
        let [d] = notifications
            .deliveries(owed.notification.id)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            (
                d.state,
                d.attempts,
                d.next_attempt_at,
                d.last_error.as_deref()
            ),
            (DeliveryState::Pending, 1, retry, Some("503"))
        );
        repo.failed(id, 2, None, "410").await.unwrap();
        let [d] = notifications
            .deliveries(owed.notification.id)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!((d.state, d.attempts), (DeliveryState::Failed, 2));
        assert!(repo.due(at(1000), 10).await.unwrap().is_empty());
        repo.delivered(id, 3, at(20)).await.unwrap();
        let [d] = notifications
            .deliveries(owed.notification.id)
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(
            (d.state, d.attempts, d.delivered_at, d.last_error),
            (DeliveryState::Delivered, 3, Some(at(20)), None)
        );
    }

    /// A rule's delivery is read before test deliveries due earlier, so
    /// tests never hold the outbox ahead of a real alert; within each,
    /// earliest first.
    async fn rule_deliveries_come_before_test_deliveries(pool: Pool) {
        let alice = owner(&pool, "alice").await;
        let c = channel(alice, AlertChannelKind::Webhook);
        SqlxAlertChannelRepo::new(pool.clone())
            .create(&c)
            .await
            .unwrap();
        let notifications = SqlxAlertNotificationRepo::new(pool.clone());
        let mut owed = Vec::new();
        for (second, test) in [(0, true), (1, true), (5, false), (6, false)] {
            let n = AlertNotification {
                test,
                ..notification(alice, at(second))
            };
            let d = delivery(&n, c.id);
            notifications
                .record(&n, std::slice::from_ref(&d))
                .await
                .unwrap();
            owed.push(d.id);
        }
        let repo = SqlxAlertOutboxRepo::new(pool);
        let read =
            |due: Vec<DueDelivery>| -> Vec<_> { due.into_iter().map(|d| d.delivery.id).collect() };
        assert_eq!(
            read(repo.due(at(10), 10).await.unwrap()),
            [owed[2], owed[3], owed[0], owed[1]]
        );
        assert_eq!(read(repo.due(at(10), 1).await.unwrap()), [owed[2]]);
    }

    async fn deleting_a_channel_drops_what_it_was_owed(pool: Pool) {
        let owed = owed(&pool).await;
        SqlxAlertChannelRepo::new(pool.clone())
            .delete(owed.channel.id)
            .await
            .unwrap();
        let repo = SqlxAlertOutboxRepo::new(pool);
        assert!(repo.due(at(100), 10).await.unwrap().is_empty());
    }
}
