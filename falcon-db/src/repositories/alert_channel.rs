//! Alert channels (adr/0072): a user's webhooks and UnifiedPush endpoints.
//! Deleting the user deletes its channels, and deleting a channel drops
//! the deliveries still owed to it.

use async_trait::async_trait;
use falcon_core::{AlertChannel, AlertChannelId, AlertChannelKind, UserId};
use tracing::instrument;

use super::alert_row::{channel_columns, row_to_channel};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait AlertChannelRepo: Send + Sync + 'static {
    /// A user that does not exist is `NotFound`.
    async fn create(&self, channel: &AlertChannel) -> Result<(), DbError>;
    async fn get(&self, id: AlertChannelId) -> Result<Option<AlertChannel>, DbError>;
    /// `user`'s channels, oldest first.
    async fn list_for_user(&self, user: UserId) -> Result<Vec<AlertChannel>, DbError>;
    /// Delete every channel, whoever's, that delivers to `url` as `kind`,
    /// and return how many there were. A browser has one subscription, and
    /// it is whoever signed in there last who is told through it.
    async fn release(&self, kind: AlertChannelKind, url: &str) -> Result<u64, DbError>;
    /// A missing channel is `NotFound`.
    async fn delete(&self, id: AlertChannelId) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxAlertChannelRepo {
    pool: Pool,
}

impl SqlxAlertChannelRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl AlertChannelRepo for SqlxAlertChannelRepo {
    #[instrument(skip(self, channel), fields(alert_channel_id = %channel.id))]
    async fn create(&self, channel: &AlertChannel) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "INSERT INTO alert_channels (",
            channel_columns!(),
            ") VALUES ($1, $2, $3, $4, $5, $6, $7)"
        ))
        .bind(channel.id.to_string())
        .bind(channel.user_id.to_string())
        .bind(&channel.name)
        .bind(channel.kind.as_str())
        .bind(&channel.url)
        .bind(channel.secret.as_deref())
        .bind(SqlTimestamp(channel.created_at))
        .execute(p)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.is_foreign_key_violation() => DbError::NotFound {
                entity: "user",
                id: channel.user_id.to_string(),
            },
            _ => DbError::Sqlx(e),
        })?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(alert_channel_id = %id))]
    async fn get(&self, id: AlertChannelId) -> Result<Option<AlertChannel>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            channel_columns!(),
            " FROM alert_channels WHERE id = $1"
        ))
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_channel)
        .transpose())
    }

    #[instrument(skip(self), fields(user_id = %user))]
    async fn list_for_user(&self, user: UserId) -> Result<Vec<AlertChannel>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            channel_columns!(),
            " FROM alert_channels WHERE user_id = $1 ORDER BY created_at, id"
        ))
        .bind(user.to_string())
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_channel)
        .collect())
    }

    #[instrument(skip(self, url))]
    async fn release(&self, kind: AlertChannelKind, url: &str) -> Result<u64, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM alert_channels WHERE kind = $1 AND url = $2"
        )
        .bind(kind.as_str())
        .bind(url)
        .execute(p)
        .await?
        .rows_affected()))
    }

    #[instrument(skip(self), fields(alert_channel_id = %id))]
    async fn delete(&self, id: AlertChannelId) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM alert_channels WHERE id = $1"
        )
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "alert_channel",
                id: id.to_string(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use assert_matches::assert_matches;
    use jiff::Timestamp;

    use super::*;
    use crate::repositories::alert_rule::tests::owner;
    use crate::repositories::user::{SqlxUserRepo, UserRepo};
    use crate::testing::contract_tests;

    contract_tests!(
        create_get_list_delete_round_trip,
        a_channel_needs_its_user_and_dies_with_it,
        a_browser_is_released_by_whoever_had_it,
    );

    async fn a_browser_is_released_by_whoever_had_it(pool: Pool) {
        let alice = owner(&pool, "alice").await;
        let bob = owner(&pool, "bob").await;
        let repo = SqlxAlertChannelRepo::new(pool);
        let push = channel(alice, AlertChannelKind::UnifiedPush);
        let mine = channel(alice, AlertChannelKind::WebPush);
        let theirs = AlertChannel {
            url: "https://web.push.apple.com/other".into(),
            ..channel(bob, AlertChannelKind::WebPush)
        };
        for c in [&push, &mine, &theirs] {
            repo.create(c).await.unwrap();
        }
        let released = repo.release(AlertChannelKind::WebPush, &mine.url).await;
        assert_eq!(released.unwrap(), 1);
        assert_eq!(repo.list_for_user(alice).await.unwrap(), vec![push]);
        assert_eq!(repo.list_for_user(bob).await.unwrap(), vec![theirs]);
    }

    pub(crate) fn channel(user: UserId, kind: AlertChannelKind) -> AlertChannel {
        AlertChannel {
            id: AlertChannelId::new(),
            user_id: user,
            name: "phone".into(),
            kind,
            url: "https://ntfy.example/up123".into(),
            secret: (kind == AlertChannelKind::Webhook).then(|| "s3cret".into()),
            created_at: Timestamp::from_second(Timestamp::now().as_second()).unwrap(),
        }
    }

    async fn create_get_list_delete_round_trip(pool: Pool) {
        let (alice, bob) = (owner(&pool, "alice").await, owner(&pool, "bob").await);
        let repo = SqlxAlertChannelRepo::new(pool);
        let hook = channel(alice, AlertChannelKind::Webhook);
        let push = channel(alice, AlertChannelKind::UnifiedPush);
        let other = channel(bob, AlertChannelKind::UnifiedPush);
        for c in [&hook, &push, &other] {
            repo.create(c).await.unwrap();
        }
        assert_eq!(repo.get(hook.id).await.unwrap(), Some(hook.clone()));
        assert_eq!(
            repo.list_for_user(alice).await.unwrap(),
            vec![hook.clone(), push.clone()]
        );
        repo.delete(hook.id).await.unwrap();
        assert_eq!(repo.list_for_user(alice).await.unwrap(), vec![push]);
        assert_matches!(repo.delete(hook.id).await, Err(DbError::NotFound { .. }));
    }

    async fn a_channel_needs_its_user_and_dies_with_it(pool: Pool) {
        let repo = SqlxAlertChannelRepo::new(pool.clone());
        assert_matches!(
            repo.create(&channel(UserId::new(), AlertChannelKind::Webhook))
                .await,
            Err(DbError::NotFound { entity: "user", .. })
        );
        let alice = owner(&pool, "alice").await;
        let c = channel(alice, AlertChannelKind::Webhook);
        repo.create(&c).await.unwrap();
        SqlxUserRepo::new(pool).delete(alice).await.unwrap();
        assert_eq!(repo.get(c.id).await.unwrap(), None);
    }
}
