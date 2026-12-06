//! Recordings: per-camera session boundaries.

use async_trait::async_trait;
use falcon_core::{CameraId, RecordingId};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Recording, RecordingStatus};

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait RecordingRepo: Send + Sync + 'static {
    async fn start(&self, camera_id: CameraId, started_at: Timestamp)
    -> Result<Recording, DbError>;
    async fn end(
        &self,
        id: RecordingId,
        ended_at: Timestamp,
        status: RecordingStatus,
    ) -> Result<(), DbError>;
    /// Record the storage key of this recording's init segment (migration
    /// 0004). Called by the recorder after the init upload succeeds.
    async fn set_init_key(&self, id: RecordingId, init_storage_key: &str) -> Result<(), DbError>;
    async fn get(&self, id: RecordingId) -> Result<Option<Recording>, DbError>;
    async fn list_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Recording>, DbError>;
    async fn list_active(&self) -> Result<Vec<Recording>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxRecordingRepo {
    pool: Pool,
}

impl SqlxRecordingRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl RecordingRepo for SqlxRecordingRepo {
    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn start(
        &self,
        camera_id: CameraId,
        started_at: Timestamp,
    ) -> Result<Recording, DbError> {
        let id = RecordingId::new();
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO recordings (id, camera_id, started_at, status) VALUES ($1, $2, $3, $4)",
        )
        .bind(id.to_string())
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(started_at))
        .bind(RecordingStatus::Active.as_str())
        .execute(p)
        .await?
        .rows_affected());
        Ok(Recording {
            id,
            camera_id,
            started_at,
            ended_at: None,
            status: RecordingStatus::Active,
            init_storage_key: None,
        })
    }

    #[instrument(skip(self), fields(recording_id = %id))]
    async fn end(
        &self,
        id: RecordingId,
        ended_at: Timestamp,
        status: RecordingStatus,
    ) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE recordings SET ended_at = $1, status = $2 WHERE id = $3"
        )
        .bind(SqlTimestamp(ended_at))
        .bind(status.as_str())
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "recording",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(recording_id = %id))]
    async fn set_init_key(&self, id: RecordingId, init_storage_key: &str) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE recordings SET init_storage_key = $1 WHERE id = $2"
        )
        .bind(init_storage_key)
        .bind(id.to_string())
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "recording",
                id: id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(recording_id = %id))]
    async fn get(&self, id: RecordingId) -> Result<Option<Recording>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, camera_id, started_at, ended_at, status, init_storage_key \
             FROM recordings WHERE id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_recording)
        .transpose())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, limit, offset))]
    async fn list_for_camera(
        &self,
        camera_id: CameraId,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<Recording>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, camera_id, started_at, ended_at, status, init_storage_key FROM recordings
             WHERE camera_id = $1 ORDER BY started_at DESC LIMIT $2 OFFSET $3",
        )
        .bind(camera_id.to_string())
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_recording)
        .collect())
    }

    #[instrument(skip(self))]
    async fn list_active(&self) -> Result<Vec<Recording>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, camera_id, started_at, ended_at, status, init_storage_key FROM recordings
             WHERE status = 'active'",
        )
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_recording)
        .collect())
    }
}

fn row_to_recording(row: &impl DbRow) -> Result<Recording, DbError> {
    let id_str: String = row.column("id")?;
    let camera_id_str: String = row.column("camera_id")?;
    let status_str: String = row.column("status")?;
    let id = Uuid::parse_str(&id_str).map_err(|e| DbError::InvalidRow {
        entity: "recording",
        source: format!("invalid recording.id {id_str:?}: {e}").into(),
    })?;
    let camera_id = Uuid::parse_str(&camera_id_str).map_err(|e| DbError::InvalidRow {
        entity: "recording",
        source: format!("invalid recording.camera_id {camera_id_str:?}: {e}").into(),
    })?;
    let status = RecordingStatus::parse(&status_str).ok_or_else(|| DbError::InvalidRow {
        entity: "recording",
        source: format!("invalid recording.status {status_str:?}").into(),
    })?;
    Ok(Recording {
        id: RecordingId::from_uuid(id),
        camera_id: CameraId::from_uuid(camera_id),
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<Option<SqlTimestamp>>("ended_at")?.map(|t| t.0),
        status,
        init_storage_key: row.column("init_storage_key")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::types::Camera;
    use falcon_core::CameraState;

    async fn make_camera(repo: &SqlxCameraRepo) -> CameraId {
        let cam = Camera {
            id: CameraId::new(),
            name: "c".into(),
            url: "rtsp://".into(),
            transport: "tcp".into(),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        repo.create(&cam).await.unwrap();
        cam.id
    }

    #[tokio::test]
    async fn start_end_round_trip() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let cid = make_camera(&cams).await;
        let recs = SqlxRecordingRepo::new(pool);
        let now = Timestamp::now();
        let r = recs.start(cid, now).await.unwrap();
        assert_eq!(r.status, RecordingStatus::Active);
        recs.end(
            r.id,
            now + SignedDuration::from_secs(60),
            RecordingStatus::Completed,
        )
        .await
        .unwrap();
        let got = recs.get(r.id).await.unwrap().unwrap();
        assert_eq!(got.status, RecordingStatus::Completed);
        assert!(got.ended_at.is_some());
    }

    #[tokio::test]
    async fn init_key_starts_null_and_round_trips() {
        // Exercises migration 0004 applied on top of 0001-0003: the
        // `init_storage_key` column exists, defaults to NULL on a fresh row,
        // and the setter persists a value read back by `get`.
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let cid = make_camera(&cams).await;
        let recs = SqlxRecordingRepo::new(pool);
        let r = recs.start(cid, Timestamp::now()).await.unwrap();
        assert_eq!(r.init_storage_key, None);
        assert_eq!(
            recs.get(r.id).await.unwrap().unwrap().init_storage_key,
            None
        );

        let key = format!("cameras/{cid}/segments/recording-{}/init.m4s", r.id);
        recs.set_init_key(r.id, &key).await.unwrap();
        assert_eq!(
            recs.get(r.id).await.unwrap().unwrap().init_storage_key,
            Some(key)
        );
    }

    #[tokio::test]
    async fn set_init_key_missing_recording_is_not_found() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let recs = SqlxRecordingRepo::new(pool);
        let err = recs
            .set_init_key(RecordingId::new(), "cameras/x/init.m4s")
            .await
            .unwrap_err();
        assert!(matches!(err, DbError::NotFound { .. }));
    }

    #[tokio::test]
    async fn list_for_camera_orders_by_started_desc() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let cid = make_camera(&cams).await;
        let recs = SqlxRecordingRepo::new(pool);
        let t0 = Timestamp::now();
        let r1 = recs.start(cid, t0).await.unwrap();
        let r2 = recs
            .start(cid, t0 + SignedDuration::from_secs(1))
            .await
            .unwrap();
        let list = recs.list_for_camera(cid, 10, 0).await.unwrap();
        assert_eq!(list[0].id, r2.id);
        assert_eq!(list[1].id, r1.id);
    }

    #[tokio::test]
    async fn list_active_filters_status() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cams = SqlxCameraRepo::new(pool.clone());
        let cid = make_camera(&cams).await;
        let recs = SqlxRecordingRepo::new(pool);
        let r = recs.start(cid, Timestamp::now()).await.unwrap();
        recs.end(r.id, Timestamp::now(), RecordingStatus::Completed)
            .await
            .unwrap();
        let _r2 = recs.start(cid, Timestamp::now()).await.unwrap();
        assert_eq!(recs.list_active().await.unwrap().len(), 1);
    }
}
