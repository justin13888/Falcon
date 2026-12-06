//! Per-camera grants (adr/0005): which cameras an account without
//! `all_cameras` may see. Deleting the account or the camera deletes the
//! grant.

use async_trait::async_trait;
use falcon_core::{CameraId, UserId};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait GrantRepo: Send + Sync + 'static {
    /// The cameras `user` is granted, ordered by camera id.
    async fn list_for_user(&self, user: UserId) -> Result<Vec<CameraId>, DbError>;
    /// Replace `user`'s grants with `cameras`, atomically. A camera or a
    /// user that does not exist is `NotFound`.
    async fn replace(&self, user: UserId, cameras: &[CameraId]) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxGrantRepo {
    pool: Pool,
}

impl SqlxGrantRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl GrantRepo for SqlxGrantRepo {
    #[instrument(skip(self), fields(user_id = %user))]
    async fn list_for_user(&self, user: UserId) -> Result<Vec<CameraId>, DbError> {
        let ids: Vec<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT camera_id FROM camera_grants WHERE user_id = $1 ORDER BY camera_id"
        )
        .bind(user.to_string())
        .fetch_all(p)
        .await?);
        ids.iter()
            .map(|s| {
                Uuid::parse_str(s)
                    .map(CameraId::from_uuid)
                    .map_err(|e| DbError::InvalidRow {
                        entity: "camera_grant",
                        source: format!("invalid camera_id {s:?}: {e}").into(),
                    })
            })
            .collect()
    }

    #[instrument(skip(self, cameras), fields(user_id = %user, grants = cameras.len()))]
    async fn replace(&self, user: UserId, cameras: &[CameraId]) -> Result<(), DbError> {
        let now = SqlTimestamp(Timestamp::now());
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query("DELETE FROM camera_grants WHERE user_id = $1")
                .bind(user.to_string())
                .execute(&mut *tx)
                .await?;
            for camera in cameras {
                sqlx::query(
                    "INSERT INTO camera_grants (user_id, camera_id, created_at)
                     VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                )
                .bind(user.to_string())
                .bind(camera.to_string())
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| match &e {
                    sqlx::Error::Database(db) if db.is_foreign_key_violation() => {
                        DbError::NotFound {
                            entity: "camera",
                            id: camera.to_string(),
                        }
                    }
                    _ => DbError::Sqlx(e),
                })?;
            }
            tx.commit().await?;
        });
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use assert_matches::assert_matches;

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::repositories::user::{SqlxUserRepo, UserRepo, tests::user};
    use crate::types::Camera;

    contract_tests!(
        replace_sets_exactly_the_given_cameras,
        unknown_camera_is_not_found_and_changes_nothing,
        deleting_a_camera_or_user_drops_its_grants,
    );
    use crate::testing::contract_tests;

    async fn camera(pool: &Pool, name: &str) -> CameraId {
        let now = Timestamp::now();
        let c = Camera {
            id: CameraId::new(),
            name: name.into(),
            url: "synthetic://x".into(),
            transport: "tcp".into(),
            state: falcon_core::CameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        };
        SqlxCameraRepo::new(pool.clone()).create(&c).await.unwrap();
        c.id
    }

    async fn replace_sets_exactly_the_given_cameras(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let (a, b, c) = (
            camera(&pool, "a").await,
            camera(&pool, "b").await,
            camera(&pool, "c").await,
        );
        let repo = SqlxGrantRepo::new(pool);
        repo.replace(u.id, &[a, b, a]).await.unwrap();
        let mut want = vec![a, b];
        want.sort_by_key(ToString::to_string);
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), want);
        repo.replace(u.id, &[c]).await.unwrap();
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), vec![c]);
        repo.replace(u.id, &[]).await.unwrap();
        assert!(repo.list_for_user(u.id).await.unwrap().is_empty());
    }

    async fn unknown_camera_is_not_found_and_changes_nothing(pool: Pool) {
        let u = user("alice");
        SqlxUserRepo::new(pool.clone()).create(&u).await.unwrap();
        let a = camera(&pool, "a").await;
        let repo = SqlxGrantRepo::new(pool);
        repo.replace(u.id, &[a]).await.unwrap();
        assert_matches!(
            repo.replace(u.id, &[CameraId::new()]).await,
            Err(DbError::NotFound {
                entity: "camera",
                ..
            })
        );
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), vec![a]);
    }

    async fn deleting_a_camera_or_user_drops_its_grants(pool: Pool) {
        let users = SqlxUserRepo::new(pool.clone());
        let (u, v) = (user("alice"), user("bob"));
        users.create(&u).await.unwrap();
        users.create(&v).await.unwrap();
        let (a, b) = (camera(&pool, "a").await, camera(&pool, "b").await);
        let repo = SqlxGrantRepo::new(pool.clone());
        repo.replace(u.id, &[a, b]).await.unwrap();
        repo.replace(v.id, &[a]).await.unwrap();
        SqlxCameraRepo::new(pool).delete(a).await.unwrap();
        assert_eq!(repo.list_for_user(u.id).await.unwrap(), vec![b]);
        users.delete(v.id).await.unwrap();
        assert!(repo.list_for_user(v.id).await.unwrap().is_empty());
    }
}
