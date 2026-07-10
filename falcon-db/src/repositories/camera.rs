//! Cameras: registration + lifecycle state.

use async_trait::async_trait;
use chrono::Utc;
use falcon_core::{CameraId, CameraState};
use sqlx::Row;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::Pool;
use crate::types::{Camera, camera_state_as_db_str, parse_camera_db_state};

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait CameraRepo: Send + Sync + 'static {
    async fn create(&self, camera: &Camera) -> Result<(), DbError>;
    async fn update(&self, camera: &Camera) -> Result<(), DbError>;
    async fn delete(&self, id: CameraId) -> Result<(), DbError>;
    async fn get(&self, id: CameraId) -> Result<Option<Camera>, DbError>;
    async fn list(&self, limit: u32, offset: u32) -> Result<Vec<Camera>, DbError>;
    async fn set_state(
        &self,
        id: CameraId,
        state: CameraState,
        detail: Option<String>,
    ) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxCameraRepo {
    pool: Pool,
}

impl SqlxCameraRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl CameraRepo for SqlxCameraRepo {
    #[instrument(skip(self), fields(camera_id = %camera.id))]
    async fn create(&self, camera: &Camera) -> Result<(), DbError> {
        sqlx::query(
            "INSERT INTO cameras
             (id, name, url, transport, state, state_detail, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(camera.id.to_string())
        .bind(&camera.name)
        .bind(&camera.url)
        .bind(&camera.transport)
        .bind(camera_state_as_db_str(camera.state))
        .bind(camera.state_detail.as_deref())
        .bind(camera.created_at)
        .bind(camera.updated_at)
        .execute(self.pool.inner())
        .await
        .map_err(|e| DbError::from_sqlx("camera", camera.id.to_string(), e))?;
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %camera.id))]
    async fn update(&self, camera: &Camera) -> Result<(), DbError> {
        let now = Utc::now();
        let res = sqlx::query(
            "UPDATE cameras SET name = ?, url = ?, transport = ?, state = ?,
             state_detail = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&camera.name)
        .bind(&camera.url)
        .bind(&camera.transport)
        .bind(camera_state_as_db_str(camera.state))
        .bind(camera.state_detail.as_deref())
        .bind(now)
        .bind(camera.id.to_string())
        .execute(self.pool.inner())
        .await?;
        if res.rows_affected() == 0 {
            return Err(DbError::NotFound {
                entity: "camera",
                id: camera.id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn delete(&self, id: CameraId) -> Result<(), DbError> {
        sqlx::query("DELETE FROM cameras WHERE id = ?")
            .bind(id.to_string())
            .execute(self.pool.inner())
            .await?;
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get(&self, id: CameraId) -> Result<Option<Camera>, DbError> {
        let row = sqlx::query(
            "SELECT id, name, url, transport, state, state_detail, created_at, updated_at
             FROM cameras WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(self.pool.inner())
        .await?;
        row.map(row_to_camera).transpose()
    }

    #[instrument(skip(self), fields(limit, offset))]
    async fn list(&self, limit: u32, offset: u32) -> Result<Vec<Camera>, DbError> {
        let rows = sqlx::query(
            "SELECT id, name, url, transport, state, state_detail, created_at, updated_at
             FROM cameras ORDER BY name ASC LIMIT ? OFFSET ?",
        )
        .bind(limit)
        .bind(offset)
        .fetch_all(self.pool.inner())
        .await?;
        rows.into_iter().map(row_to_camera).collect()
    }

    #[instrument(skip(self), fields(camera_id = %id, state = camera_state_as_db_str(state)))]
    async fn set_state(
        &self,
        id: CameraId,
        state: CameraState,
        detail: Option<String>,
    ) -> Result<(), DbError> {
        let now = Utc::now();
        let res = sqlx::query(
            "UPDATE cameras SET state = ?, state_detail = ?, updated_at = ? WHERE id = ?",
        )
        .bind(camera_state_as_db_str(state))
        .bind(detail.as_deref())
        .bind(now)
        .bind(id.to_string())
        .execute(self.pool.inner())
        .await?;
        if res.rows_affected() == 0 {
            return Err(DbError::NotFound {
                entity: "camera",
                id: id.to_string(),
            });
        }
        Ok(())
    }
}

fn row_to_camera(row: sqlx::sqlite::SqliteRow) -> Result<Camera, DbError> {
    let id_str: String = row.try_get("id")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "camera",
        source: anyhow::anyhow!("invalid camera.id {id_str:?}: {e}"),
    })?;
    let state_str: String = row.try_get("state")?;
    let state = parse_camera_db_state(&state_str).ok_or_else(|| DbError::InvalidRow {
        entity: "camera",
        source: anyhow::anyhow!("invalid camera.state {state_str:?}"),
    })?;
    Ok(Camera {
        id: CameraId::from_uuid(id),
        name: row.try_get("name")?,
        url: row.try_get("url")?,
        transport: row.try_get("transport")?,
        state,
        state_detail: row.try_get("state_detail")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::Pool;

    fn make_camera(name: &str) -> Camera {
        let now = Utc::now();
        Camera {
            id: CameraId::new(),
            name: name.to_string(),
            url: "rtsp://cam.lan/main".into(),
            transport: "tcp".into(),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn create_get_list_round_trip() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("front");
        repo.create(&cam).await.unwrap();
        let got = repo.get(cam.id).await.unwrap().unwrap();
        assert_eq!(got, cam);
        let listed = repo.list(50, 0).await.unwrap();
        assert_eq!(listed.len(), 1);
    }

    #[tokio::test]
    async fn list_paginates_ordered_by_name() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        for name in ["a", "b", "c", "d"] {
            repo.create(&make_camera(name)).await.unwrap();
        }
        let page = repo.list(2, 0).await.unwrap();
        assert_eq!(
            page.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let page = repo.list(2, 2).await.unwrap();
        assert_eq!(
            page.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            vec!["c", "d"]
        );
    }

    #[tokio::test]
    async fn set_state_changes_state() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("back");
        repo.create(&cam).await.unwrap();
        repo.set_state(cam.id, CameraState::Healthy, Some("ok".into()))
            .await
            .unwrap();
        let got = repo.get(cam.id).await.unwrap().unwrap();
        assert_eq!(got.state, CameraState::Healthy);
        assert_eq!(got.state_detail.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn update_returns_not_found_for_unknown_id() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let mut cam = make_camera("ghost");
        cam.name = "renamed".into();
        let err = repo.update(&cam).await.unwrap_err();
        assert!(matches!(
            err,
            DbError::NotFound {
                entity: "camera",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn set_state_returns_not_found_for_unknown_id() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let err = repo
            .set_state(CameraId::new(), CameraState::Healthy, None)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            DbError::NotFound {
                entity: "camera",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn duplicate_id_is_a_conflict() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("x");
        repo.create(&cam).await.unwrap();
        let err = repo.create(&cam).await.unwrap_err();
        assert!(matches!(
            err,
            DbError::Conflict {
                entity: "camera",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn delete_removes_row() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("c");
        repo.create(&cam).await.unwrap();
        repo.delete(cam.id).await.unwrap();
        assert!(repo.get(cam.id).await.unwrap().is_none());
    }
}
