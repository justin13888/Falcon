//! The per-camera recording and zone columns, stored as JSON.

use falcon_core::CameraId;
use jiff::Timestamp;

use super::SqlxCameraRepo;
use crate::error::DbError;
use crate::pool::on_pool;
use crate::row::DbRow;
use crate::time::SqlTimestamp;

/// A camera column holding a JSON list: NULL means none.
#[derive(Debug, Clone, Copy)]
pub(super) enum OverrideColumn {
    Zones,
    Masks,
    Recording,
}

impl OverrideColumn {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Zones => "zones_json",
            Self::Masks => "masks_json",
            Self::Recording => "recording_json",
        }
    }

    fn select(self) -> &'static str {
        match self {
            Self::Zones => "SELECT zones_json FROM cameras WHERE id = $1",
            Self::Masks => "SELECT masks_json FROM cameras WHERE id = $1",
            Self::Recording => "SELECT recording_json FROM cameras WHERE id = $1",
        }
    }

    pub(super) fn update(self) -> &'static str {
        match self {
            Self::Zones => {
                "UPDATE cameras SET zones_json = $1, updated_at = $2,
                 config_revision = config_revision + 1 WHERE id = $3"
            }
            Self::Masks => {
                "UPDATE cameras SET masks_json = $1, updated_at = $2,
                 config_revision = config_revision + 1 WHERE id = $3"
            }
            Self::Recording => {
                "UPDATE cameras SET recording_json = $1, updated_at = $2,
                 config_revision = config_revision + 1 WHERE id = $3"
            }
        }
    }
}

impl SqlxCameraRepo {
    pub(super) async fn get_json_override<T: serde::de::DeserializeOwned>(
        &self,
        id: CameraId,
        column: OverrideColumn,
    ) -> Result<Option<T>, DbError> {
        let name = column.name();
        // Outer `None`: no such camera. Inner `None`: the column is NULL.
        let raw: Option<Option<String>> = on_pool!(self.pool, |p| sqlx::query(column.select())
            .bind(id.to_string())
            .fetch_optional(p)
            .await?
            .map(|row| row.column(name))
            .transpose()?);
        let Some(raw) = raw else {
            return Err(DbError::NotFound {
                entity: "camera",
                id: id.to_string(),
            });
        };
        raw.map(|json| {
            serde_json::from_str(&json).map_err(|e| DbError::InvalidRow {
                entity: "camera",
                source: format!("invalid camera.{name}: {e}").into(),
            })
        })
        .transpose()
    }

    pub(super) async fn set_json_override<T: serde::Serialize>(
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
        let now = SqlTimestamp(Timestamp::now());
        let affected = on_pool!(self.pool, |p| sqlx::query(column.update())
            .bind(json)
            .bind(now)
            .bind(id.to_string())
            .execute(p)
            .await?
            .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "camera",
                id: id.to_string(),
            });
        }
        Ok(())
    }
}
