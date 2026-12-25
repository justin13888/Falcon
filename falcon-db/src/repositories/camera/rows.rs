//! Encoding and decoding camera rows.

use falcon_core::CameraId;
use uuid::Uuid;

use super::CameraRecord;
use crate::error::DbError;
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Camera, parse_camera_db_state};

/// A [`CameraRecord`]'s JSON columns, encoded for a write.
pub(super) struct RecordColumns {
    pub(super) settings: String,
    pub(super) zones: Option<String>,
    pub(super) masks: Option<String>,
}

impl RecordColumns {
    pub(super) fn encode(record: &CameraRecord) -> Result<Self, DbError> {
        fn json<T: serde::Serialize>(name: &str, value: &T) -> Result<String, DbError> {
            serde_json::to_string(value).map_err(|e| DbError::InvalidRow {
                entity: "camera",
                source: format!("unserializable camera.{name}: {e}").into(),
            })
        }
        Ok(Self {
            settings: json("settings_json", &record.settings)?,
            zones: (!record.zones.is_empty())
                .then(|| json("zones_json", &record.zones))
                .transpose()?,
            masks: (!record.masks.is_empty())
                .then(|| json("masks_json", &record.masks))
                .transpose()?,
        })
    }
}

pub(super) fn row_to_record(row: &impl DbRow) -> Result<CameraRecord, DbError> {
    fn json<T: serde::de::DeserializeOwned + Default>(
        row: &impl DbRow,
        name: &str,
    ) -> Result<T, DbError> {
        let raw: Option<String> = row.column(name)?;
        raw.map_or_else(
            || Ok(T::default()),
            |raw| {
                serde_json::from_str(&raw).map_err(|e| DbError::InvalidRow {
                    entity: "camera",
                    source: format!("invalid camera.{name}: {e}").into(),
                })
            },
        )
    }
    Ok(CameraRecord {
        camera: row_to_camera(row)?,
        settings: json(row, "settings_json")?,
        zones: json(row, "zones_json")?,
        masks: json(row, "masks_json")?,
        credentials_sealed: row.column("credentials_sealed")?,
        config_revision: row.column("config_revision")?,
    })
}

pub(super) fn parse_camera_id(row: &impl DbRow) -> Result<CameraId, DbError> {
    let id_str: String = row.column("id")?;
    Uuid::parse_str(&id_str)
        .map(CameraId::from_uuid)
        .map_err(|e| DbError::InvalidRow {
            entity: "camera",
            source: format!("invalid camera.id {id_str:?}: {e}").into(),
        })
}

pub(super) fn row_to_camera(row: &impl DbRow) -> Result<Camera, DbError> {
    let id = parse_camera_id(row)?.as_uuid();
    let state_str: String = row.column("state")?;
    let state = parse_camera_db_state(&state_str).ok_or_else(|| DbError::InvalidRow {
        entity: "camera",
        source: format!("invalid camera.state {state_str:?}").into(),
    })?;
    Ok(Camera {
        id: CameraId::from_uuid(id),
        name: row.column("name")?,
        url: row.column("url")?,
        transport: row.column("transport")?,
        state,
        state_detail: row.column("state_detail")?,
        created_at: row.column::<SqlTimestamp>("created_at")?.0,
        updated_at: row.column::<SqlTimestamp>("updated_at")?.0,
    })
}
