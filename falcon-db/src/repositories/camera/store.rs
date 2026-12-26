//! The SQL behind [`CameraRepo`].

use async_trait::async_trait;
use falcon_core::{CameraId, CameraState, MaskConfig, RecordingSettings, ZoneConfig};
use jiff::Timestamp;
use tracing::instrument;

use super::json_columns::JsonColumn;
use super::rows::{RecordColumns, parse_camera_id, row_to_camera, row_to_record};
use super::{CameraRecord, CameraRepo, SqlxCameraRepo};
use crate::error::DbError;
use crate::pool::on_pool;
use crate::repositories::camera_lease::on_clock;
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Camera, camera_state_as_db_str};

/// Why writing `camera` failed: its name is another one's (adr/0089), its id
/// is, or the database's own reason. PostgreSQL says which index refused,
/// SQLite only which column.
fn write_error(camera: &Camera, e: sqlx::Error) -> DbError {
    let name_taken = e.as_database_error().is_some_and(|db| {
        db.is_unique_violation()
            && (db.constraint() == Some("idx_cameras_name")
                || db.message().contains("cameras.name"))
    });
    if name_taken {
        return DbError::NameTaken {
            entity: "camera",
            name: camera.name.clone(),
        };
    }
    DbError::from_sqlx("camera", camera.id.to_string(), e)
}

#[async_trait]
impl CameraRepo for SqlxCameraRepo {
    #[instrument(skip(self, record), fields(camera_id = %record.camera.id))]
    async fn create_record(&self, record: &CameraRecord) -> Result<(), DbError> {
        let columns = RecordColumns::encode(record)?;
        let camera = &record.camera;
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO cameras
             (id, name, url, transport, state, state_detail, created_at, updated_at,
              settings_json, zones_json, masks_json, credentials_sealed, config_revision)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 1)",
        )
        .bind(camera.id.to_string())
        .bind(&camera.name)
        .bind(&camera.url)
        .bind(&camera.transport)
        .bind(camera_state_as_db_str(camera.state))
        .bind(camera.state_detail.as_deref())
        .bind(SqlTimestamp(camera.created_at))
        .bind(SqlTimestamp(camera.updated_at))
        .bind(&columns.settings)
        .bind(&columns.zones)
        .bind(&columns.masks)
        .bind(record.credentials_sealed.as_deref())
        .execute(p)
        .await
        .map(|_| ()))
        .map_err(|e| write_error(camera, e))
    }

    #[instrument(skip(self, record), fields(camera_id = %record.camera.id))]
    async fn update_record(&self, record: &CameraRecord) -> Result<i64, DbError> {
        let columns = RecordColumns::encode(record)?;
        let camera = &record.camera;
        let revision: Option<i64> = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE cameras SET name = $1, url = $2, transport = $3, settings_json = $4,
             zones_json = $5, masks_json = $6, credentials_sealed = $7, updated_at = $8,
             config_revision = config_revision + 1
             WHERE id = $9 AND config_revision = $10 RETURNING config_revision",
        )
        .bind(&camera.name)
        .bind(&camera.url)
        .bind(&camera.transport)
        .bind(&columns.settings)
        .bind(&columns.zones)
        .bind(&columns.masks)
        .bind(record.credentials_sealed.as_deref())
        .bind(SqlTimestamp(Timestamp::now()))
        .bind(camera.id.to_string())
        .bind(record.config_revision)
        .fetch_optional(p)
        .await
        .map_err(|e| write_error(camera, e))?
        .map(|row| row.column("config_revision"))
        .transpose()?);
        if let Some(revision) = revision {
            return Ok(revision);
        }
        // Nothing matched: either the camera is gone or someone else wrote
        // its configuration after this record was read.
        match self.get(camera.id).await? {
            None => Err(DbError::NotFound {
                entity: "camera",
                id: camera.id.to_string(),
            }),
            Some(_) => Err(DbError::Conflict {
                entity: "camera",
                key: format!(
                    "{} configuration revision {} is stale",
                    camera.id, record.config_revision
                ),
            }),
        }
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get_record(&self, id: CameraId) -> Result<Option<CameraRecord>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, name, url, transport, state, state_detail, created_at, updated_at,
             settings_json, zones_json, masks_json, credentials_sealed, config_revision
             FROM cameras WHERE id = $1"
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_record)
        .transpose())
    }

    #[instrument(skip(self))]
    async fn config_revisions(&self) -> Result<Vec<(CameraId, i64)>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, config_revision FROM cameras ORDER BY id"
        )
        .fetch_all(p)
        .await?
        .iter()
        .map(|row| Ok((parse_camera_id(row)?, row.column("config_revision")?)))
        .collect())
    }

    #[instrument(skip(self), fields(camera_id = %camera.id))]
    async fn create(&self, camera: &Camera) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO cameras
             (id, name, url, transport, state, state_detail, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(camera.id.to_string())
        .bind(&camera.name)
        .bind(&camera.url)
        .bind(&camera.transport)
        .bind(camera_state_as_db_str(camera.state))
        .bind(camera.state_detail.as_deref())
        .bind(SqlTimestamp(camera.created_at))
        .bind(SqlTimestamp(camera.updated_at))
        .execute(p)
        .await
        .map(|_| ()))
        .map_err(|e| write_error(camera, e))
    }

    #[instrument(skip(self), fields(camera_id = %camera.id))]
    async fn update(&self, camera: &Camera) -> Result<(), DbError> {
        let now = Timestamp::now();
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE cameras SET name = $1, url = $2, transport = $3, state = $4,
             state_detail = $5, updated_at = $6, config_revision = config_revision + 1
             WHERE id = $7",
        )
        .bind(&camera.name)
        .bind(&camera.url)
        .bind(&camera.transport)
        .bind(camera_state_as_db_str(camera.state))
        .bind(camera.state_detail.as_deref())
        .bind(SqlTimestamp(now))
        .bind(camera.id.to_string())
        .execute(p)
        .await
        .map_err(|e| write_error(camera, e))?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "camera",
                id: camera.id.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn delete(&self, id: CameraId) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            // An export's lapsed lease holds nothing (adr/0066).
            sqlx::query("DELETE FROM retention_holds WHERE camera_id = $1 AND expires_at <= $2")
                .bind(id.to_string())
                .bind(SqlTimestamp(Timestamp::now()))
                .execute(&mut *tx)
                .await?;
            sqlx::query("DELETE FROM cameras WHERE id = $1")
                .bind(id.to_string())
                .execute(&mut *tx)
                .await
                .map_err(|e| match &e {
                    // Every other reference to a camera cascades.
                    sqlx::Error::Database(db) if db.is_foreign_key_violation() => DbError::Held {
                        entity: "camera",
                        id: id.to_string(),
                    },
                    _ => DbError::Sqlx(e),
                })?;
            // The cascade took its chunks, and the activity rows live only as
            // long as those do (adr/0070).
            sqlx::query("DELETE FROM activity_buckets WHERE camera_id = $1")
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        });
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get(&self, id: CameraId) -> Result<Option<Camera>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, name, url, transport, state, state_detail, created_at, updated_at
             FROM cameras WHERE id = $1",
        )
        .bind(id.to_string())
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_camera)
        .transpose())
    }

    #[instrument(skip(self), fields(limit, offset))]
    async fn list(&self, limit: u32, offset: u32) -> Result<Vec<Camera>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT id, name, url, transport, state, state_detail, created_at, updated_at
             FROM cameras ORDER BY name ASC LIMIT $1 OFFSET $2",
        )
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_camera)
        .collect())
    }

    #[instrument(skip(self), fields(camera_id = %id, state = camera_state_as_db_str(state)))]
    async fn set_state(
        &self,
        id: CameraId,
        state: CameraState,
        detail: Option<String>,
    ) -> Result<bool, DbError> {
        let now = Timestamp::now();
        // Judged by the statement that writes: it may have waited long for
        // its connection. A process that is alone has no id, which no holder
        // differs from.
        let affected = on_clock!(self.pool, |p| sqlx::query(concat!(
            "UPDATE cameras SET state = $1, state_detail = $2, updated_at = $3 WHERE id = $4
             AND NOT EXISTS (SELECT 1 FROM camera_leases l
                 WHERE l.camera_id = cameras.id AND l.holder <> $5 AND l.expires_at > ",
            now!(),
            ")"
        ))
        .bind(camera_state_as_db_str(state))
        .bind(detail.as_deref())
        .bind(SqlTimestamp(now))
        .bind(id.to_string())
        .bind(self.replica.map(|replica| replica.to_string()))
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 && self.get(id).await?.is_none() {
            return Err(DbError::NotFound {
                entity: "camera",
                id: id.to_string(),
            });
        }
        Ok(affected > 0)
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get_zones(&self, id: CameraId) -> Result<Option<Vec<ZoneConfig>>, DbError> {
        self.get_json_column(id, JsonColumn::Zones).await
    }

    #[instrument(skip(self, zones), fields(camera_id = %id, is_set = zones.is_some()))]
    async fn set_zones(&self, id: CameraId, zones: Option<Vec<ZoneConfig>>) -> Result<(), DbError> {
        self.set_json_column(id, JsonColumn::Zones, zones).await
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get_masks(&self, id: CameraId) -> Result<Option<Vec<MaskConfig>>, DbError> {
        self.get_json_column(id, JsonColumn::Masks).await
    }

    #[instrument(skip(self, masks), fields(camera_id = %id, is_set = masks.is_some()))]
    async fn set_masks(&self, id: CameraId, masks: Option<Vec<MaskConfig>>) -> Result<(), DbError> {
        self.set_json_column(id, JsonColumn::Masks, masks).await
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get_recording(&self, id: CameraId) -> Result<Option<RecordingSettings>, DbError> {
        self.get_json_column(id, JsonColumn::Recording).await
    }

    #[instrument(skip(self, settings), fields(camera_id = %id, is_set = settings.is_some()))]
    async fn set_recording(
        &self,
        id: CameraId,
        settings: Option<RecordingSettings>,
    ) -> Result<(), DbError> {
        self.set_json_column(id, JsonColumn::Recording, settings)
            .await
    }
}
