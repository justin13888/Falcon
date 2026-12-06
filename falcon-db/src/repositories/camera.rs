//! Cameras: registration + lifecycle state.

use async_trait::async_trait;
use falcon_core::{CameraId, CameraState, MaskConfig, ZoneConfig};
use jiff::Timestamp;
use sqlx::Row;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::Pool;
use crate::time::SqlTimestamp;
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
    /// The camera's motion-zone runtime override (`cameras.zones_json`,
    /// db/schema.md migration 0006). `Ok(None)` = the column is NULL and
    /// zones are config-managed for this camera; `Ok(Some(zones))` = a
    /// mutation-written override, authoritative over the config file
    /// (stream/recording.md precedence rule). A missing camera row is
    /// `NotFound`; an unparsable column is `InvalidRow`.
    async fn get_zones(&self, id: CameraId) -> Result<Option<Vec<ZoneConfig>>, DbError>;
    /// Write (`Some`) or clear (`None`) the zone override. Validation is the
    /// caller's contract (api/graphql.md zone mutations run falcon-core's
    /// zone validation before persisting); the repository stores what it is
    /// given. 0 rows → `NotFound`.
    async fn set_zones(&self, id: CameraId, zones: Option<Vec<ZoneConfig>>) -> Result<(), DbError>;
    /// The camera's analysis-mask runtime override (`cameras.masks_json`,
    /// migration 0011, adr/0037), with `get_zones`' semantics: `Ok(None)` =
    /// config-managed, `Ok(Some(masks))` = an API-written override.
    async fn get_masks(&self, id: CameraId) -> Result<Option<Vec<MaskConfig>>, DbError>;
    /// Write (`Some`) or clear (`None`) the mask override. Validation is the
    /// caller's contract. 0 rows → `NotFound`.
    async fn set_masks(&self, id: CameraId, masks: Option<Vec<MaskConfig>>) -> Result<(), DbError>;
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
        .bind(SqlTimestamp(camera.created_at))
        .bind(SqlTimestamp(camera.updated_at))
        .execute(self.pool.inner())
        .await
        .map_err(|e| DbError::from_sqlx("camera", camera.id.to_string(), e))?;
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %camera.id))]
    async fn update(&self, camera: &Camera) -> Result<(), DbError> {
        let now = Timestamp::now();
        let res = sqlx::query(
            "UPDATE cameras SET name = ?, url = ?, transport = ?, state = ?,
             state_detail = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&camera.name)
        .bind(&camera.url)
        .bind(&camera.transport)
        .bind(camera_state_as_db_str(camera.state))
        .bind(camera.state_detail.as_deref())
        .bind(SqlTimestamp(now))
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
        let now = Timestamp::now();
        let res = sqlx::query(
            "UPDATE cameras SET state = ?, state_detail = ?, updated_at = ? WHERE id = ?",
        )
        .bind(camera_state_as_db_str(state))
        .bind(detail.as_deref())
        .bind(SqlTimestamp(now))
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

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get_zones(&self, id: CameraId) -> Result<Option<Vec<ZoneConfig>>, DbError> {
        self.get_json_override(id, OverrideColumn::Zones).await
    }

    #[instrument(skip(self, zones), fields(camera_id = %id, override_set = zones.is_some()))]
    async fn set_zones(&self, id: CameraId, zones: Option<Vec<ZoneConfig>>) -> Result<(), DbError> {
        self.set_json_override(id, OverrideColumn::Zones, zones)
            .await
    }

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get_masks(&self, id: CameraId) -> Result<Option<Vec<MaskConfig>>, DbError> {
        self.get_json_override(id, OverrideColumn::Masks).await
    }

    #[instrument(skip(self, masks), fields(camera_id = %id, override_set = masks.is_some()))]
    async fn set_masks(&self, id: CameraId, masks: Option<Vec<MaskConfig>>) -> Result<(), DbError> {
        self.set_json_override(id, OverrideColumn::Masks, masks)
            .await
    }
}

/// A camera column holding a JSON runtime override: NULL means the config
/// file manages the value.
#[derive(Debug, Clone, Copy)]
enum OverrideColumn {
    Zones,
    Masks,
}

impl OverrideColumn {
    fn name(self) -> &'static str {
        match self {
            Self::Zones => "zones_json",
            Self::Masks => "masks_json",
        }
    }

    fn select(self) -> &'static str {
        match self {
            Self::Zones => "SELECT zones_json FROM cameras WHERE id = ?",
            Self::Masks => "SELECT masks_json FROM cameras WHERE id = ?",
        }
    }

    fn update(self) -> &'static str {
        match self {
            Self::Zones => "UPDATE cameras SET zones_json = ?, updated_at = ? WHERE id = ?",
            Self::Masks => "UPDATE cameras SET masks_json = ?, updated_at = ? WHERE id = ?",
        }
    }
}

impl SqlxCameraRepo {
    async fn get_json_override<T: serde::de::DeserializeOwned>(
        &self,
        id: CameraId,
        column: OverrideColumn,
    ) -> Result<Option<T>, DbError> {
        let name = column.name();
        let row = sqlx::query(column.select())
            .bind(id.to_string())
            .fetch_optional(self.pool.inner())
            .await?;
        let Some(row) = row else {
            return Err(DbError::NotFound {
                entity: "camera",
                id: id.to_string(),
            });
        };
        let raw: Option<String> = row.try_get(name)?;
        raw.map(|json| {
            serde_json::from_str(&json).map_err(|e| DbError::InvalidRow {
                entity: "camera",
                source: format!("invalid camera.{name}: {e}").into(),
            })
        })
        .transpose()
    }

    async fn set_json_override<T: serde::Serialize>(
        &self,
        id: CameraId,
        column: OverrideColumn,
        value: Option<T>,
    ) -> Result<(), DbError> {
        let name = column.name();
        let json = value
            .map(|v| {
                serde_json::to_string(&v).map_err(|e| DbError::InvalidRow {
                    entity: "camera",
                    source: format!("unserializable camera.{name}: {e}").into(),
                })
            })
            .transpose()?;
        let res = sqlx::query(column.update())
            .bind(json)
            .bind(SqlTimestamp(Timestamp::now()))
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
        source: format!("invalid camera.id {id_str:?}: {e}").into(),
    })?;
    let state_str: String = row.try_get("state")?;
    let state = parse_camera_db_state(&state_str).ok_or_else(|| DbError::InvalidRow {
        entity: "camera",
        source: format!("invalid camera.state {state_str:?}").into(),
    })?;
    Ok(Camera {
        id: CameraId::from_uuid(id),
        name: row.try_get("name")?,
        url: row.try_get("url")?,
        transport: row.try_get("transport")?,
        state,
        state_detail: row.try_get("state_detail")?,
        created_at: row.try_get::<SqlTimestamp, _>("created_at")?.0,
        updated_at: row.try_get::<SqlTimestamp, _>("updated_at")?.0,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::Timestamp;

    use super::*;
    use crate::Pool;

    fn make_camera(name: &str) -> Camera {
        let now = Timestamp::now();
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

    /// S77: the zone override round-trips — NULL (config-managed) by
    /// default, `Some` after `set_zones`, and NULL again after clearing.
    #[tokio::test]
    async fn zone_override_round_trips_and_clears() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("zoned");
        repo.create(&cam).await.unwrap();

        assert!(
            repo.get_zones(cam.id).await.unwrap().is_none(),
            "a fresh camera has no override (config-managed)"
        );

        let zones = vec![ZoneConfig {
            name: "porch".into(),
            polygon: vec![[0.1, 0.1], [0.9, 0.1], [0.9, 0.9]],
            sensitivity: Some(0.03),
            objects: vec!["person".into()],
            min_area: 0.01,
            loitering_seconds: 4.0,
        }];
        repo.set_zones(cam.id, Some(zones.clone())).await.unwrap();
        let got = repo.get_zones(cam.id).await.unwrap().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].name, "porch");
        assert_eq!(got[0].polygon, zones[0].polygon);
        assert_eq!(got[0].sensitivity, Some(0.03));
        assert_eq!(got, zones, "object filters round-trip through zones_json");

        // An explicit empty override is distinct from NULL: it means "no
        // zones" (the implicit whole-frame zone), not "config-managed".
        repo.set_zones(cam.id, Some(Vec::new())).await.unwrap();
        assert_eq!(repo.get_zones(cam.id).await.unwrap(), Some(Vec::new()));

        repo.set_zones(cam.id, None).await.unwrap();
        assert!(repo.get_zones(cam.id).await.unwrap().is_none());
    }

    /// Migration 0011: the mask override is NULL by default, round-trips,
    /// and is independent of the zone override.
    #[tokio::test]
    async fn mask_override_round_trips_independently_of_zones() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("masked");
        repo.create(&cam).await.unwrap();
        assert!(repo.get_masks(cam.id).await.unwrap().is_none());
        let masks = vec![MaskConfig {
            name: "neighbour".into(),
            polygon: vec![[0.0, 0.0], [0.3, 0.0], [0.3, 0.3]],
        }];
        repo.set_masks(cam.id, Some(masks.clone())).await.unwrap();
        assert_eq!(repo.get_masks(cam.id).await.unwrap(), Some(masks));
        assert!(
            repo.get_zones(cam.id).await.unwrap().is_none(),
            "masks never write the zone override"
        );
        repo.set_masks(cam.id, None).await.unwrap();
        assert!(repo.get_masks(cam.id).await.unwrap().is_none());
        assert!(matches!(
            repo.set_masks(CameraId::new(), None).await.unwrap_err(),
            DbError::NotFound { .. }
        ));
    }

    #[tokio::test]
    async fn zone_ops_on_unknown_camera_are_not_found() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool);
        let ghost = CameraId::new();
        assert!(matches!(
            repo.get_zones(ghost).await.unwrap_err(),
            DbError::NotFound {
                entity: "camera",
                ..
            }
        ));
        assert!(matches!(
            repo.set_zones(ghost, None).await.unwrap_err(),
            DbError::NotFound {
                entity: "camera",
                ..
            }
        ));
    }

    /// An out-of-band corrupt `zones_json` is a loud `InvalidRow`, never a
    /// silently empty zone list (db/schema.md A2).
    #[tokio::test]
    async fn corrupt_zones_json_is_invalid_row() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repo = SqlxCameraRepo::new(pool.clone());
        let cam = make_camera("corrupt");
        repo.create(&cam).await.unwrap();
        sqlx::query("UPDATE cameras SET zones_json = 'not json' WHERE id = ?")
            .bind(cam.id.to_string())
            .execute(pool.inner())
            .await
            .unwrap();
        assert!(matches!(
            repo.get_zones(cam.id).await.unwrap_err(),
            DbError::InvalidRow {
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
