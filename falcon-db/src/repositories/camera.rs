//! Cameras: their whole configuration (adr/0046) and lifecycle state.

use async_trait::async_trait;
use falcon_core::{
    CameraId, CameraSettings, CameraState, MaskConfig, RecordingSettings, ReplicaId, ZoneConfig,
};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use super::camera_lease::on_clock;
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Camera, camera_state_as_db_str, parse_camera_db_state};

/// A camera's whole stored configuration (adr/0046): its row, settings
/// document, zones, masks and sealed credentials, with the revision every
/// configuration write bumps.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraRecord {
    pub camera: Camera,
    /// `settings_json`; a NULL column reads as the defaults.
    pub settings: CameraSettings,
    /// `zones_json`; NULL reads as none, and none is written as NULL.
    pub zones: Vec<ZoneConfig>,
    /// `masks_json`, the same way.
    pub masks: Vec<MaskConfig>,
    /// The username and password sealed under the master key; `None` is
    /// anonymous.
    pub credentials_sealed: Option<Vec<u8>>,
    /// Bumped by the store on every configuration write, never by a state
    /// change. On `update_record` it is the revision the record was read
    /// at, which the stored one must still equal; `create_record` ignores it.
    pub config_revision: i64,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait CameraRepo: Send + Sync + 'static {
    /// Insert a camera with its whole configuration in one statement, at
    /// configuration revision 1.
    async fn create_record(&self, record: &CameraRecord) -> Result<(), DbError>;
    /// Replace a camera's name, URL, transport, settings, zones, masks and
    /// credentials in one statement, leaving its state alone, and return
    /// the new configuration revision. The write happens only while the
    /// stored revision is still `record.config_revision`; a stale one is
    /// [`DbError::Conflict`] and writes nothing. No such camera → `NotFound`.
    async fn update_record(&self, record: &CameraRecord) -> Result<i64, DbError>;
    /// A camera's whole stored configuration.
    async fn get_record(&self, id: CameraId) -> Result<Option<CameraRecord>, DbError>;
    /// Every camera's configuration revision, for the reconciler's poll.
    async fn config_revisions(&self) -> Result<Vec<(CameraId, i64)>, DbError>;
    async fn create(&self, camera: &Camera) -> Result<(), DbError>;
    async fn update(&self, camera: &Camera) -> Result<(), DbError>;
    /// Delete a camera and, by cascade, the rows of its footage, whose
    /// objects the orphan sweep then collects. `Held` while a retention
    /// hold is on any of it (adr/0064).
    async fn delete(&self, id: CameraId) -> Result<(), DbError>;
    async fn get(&self, id: CameraId) -> Result<Option<Camera>, DbError>;
    async fn list(&self, limit: u32, offset: u32) -> Result<Vec<Camera>, DbError>;
    /// Write the camera's lifecycle state. Returns whether it was written:
    /// while another replica holds the camera's lease the state is that
    /// one's to write, however late this write comes (adr/0075). No such
    /// camera → `NotFound`.
    async fn set_state(
        &self,
        id: CameraId,
        state: CameraState,
        detail: Option<String>,
    ) -> Result<bool, DbError>;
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
    /// migration 0011, adr/0038), with `get_zones`' semantics: `Ok(None)` =
    /// config-managed, `Ok(Some(masks))` = an API-written override.
    async fn get_masks(&self, id: CameraId) -> Result<Option<Vec<MaskConfig>>, DbError>;
    /// Write (`Some`) or clear (`None`) the mask override. Validation is the
    /// caller's contract. 0 rows → `NotFound`.
    async fn set_masks(&self, id: CameraId, masks: Option<Vec<MaskConfig>>) -> Result<(), DbError>;
    /// The camera's recording-settings runtime override
    /// (`cameras.recording_json`, migration 0015, adr/0044), with
    /// `get_zones`' semantics: `Ok(None)` = config-managed,
    /// `Ok(Some(settings))` = an API-written override.
    async fn get_recording(&self, id: CameraId) -> Result<Option<RecordingSettings>, DbError>;
    /// Write (`Some`) or clear (`None`) the recording-settings override.
    /// Validation is the caller's contract. 0 rows → `NotFound`.
    async fn set_recording(
        &self,
        id: CameraId,
        settings: Option<RecordingSettings>,
    ) -> Result<(), DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxCameraRepo {
    pool: Pool,
    replica: Option<ReplicaId>,
}

impl SqlxCameraRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self {
            pool,
            replica: None,
        }
    }

    /// Write camera states as `replica`, which leaves the ones of cameras
    /// other replicas hold alone. `None` is a process alone on its database.
    #[must_use]
    pub fn as_replica(self, replica: Option<ReplicaId>) -> Self {
        Self { replica, ..self }
    }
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
        .map_err(|e| DbError::from_sqlx("camera", camera.id.to_string(), e))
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
        .await?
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
        .map_err(|e| DbError::from_sqlx("camera", camera.id.to_string(), e))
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
        .await?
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
            // An export's lapsed lease holds nothing (adr/0064).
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

    #[instrument(skip(self), fields(camera_id = %id))]
    async fn get_recording(&self, id: CameraId) -> Result<Option<RecordingSettings>, DbError> {
        self.get_json_override(id, OverrideColumn::Recording).await
    }

    #[instrument(skip(self, settings), fields(camera_id = %id, override_set = settings.is_some()))]
    async fn set_recording(
        &self,
        id: CameraId,
        settings: Option<RecordingSettings>,
    ) -> Result<(), DbError> {
        self.set_json_override(id, OverrideColumn::Recording, settings)
            .await
    }
}

/// A camera column holding a JSON list: NULL means none.
#[derive(Debug, Clone, Copy)]
enum OverrideColumn {
    Zones,
    Masks,
    Recording,
}

impl OverrideColumn {
    fn name(self) -> &'static str {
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

    fn update(self) -> &'static str {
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
    async fn get_json_override<T: serde::de::DeserializeOwned>(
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

/// A [`CameraRecord`]'s JSON columns, encoded for a write.
struct RecordColumns {
    settings: String,
    zones: Option<String>,
    masks: Option<String>,
}

impl RecordColumns {
    fn encode(record: &CameraRecord) -> Result<Self, DbError> {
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

fn row_to_record(row: &impl DbRow) -> Result<CameraRecord, DbError> {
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

fn parse_camera_id(row: &impl DbRow) -> Result<CameraId, DbError> {
    let id_str: String = row.column("id")?;
    Uuid::parse_str(&id_str)
        .map(CameraId::from_uuid)
        .map_err(|e| DbError::InvalidRow {
            entity: "camera",
            source: format!("invalid camera.id {id_str:?}: {e}").into(),
        })
}

fn row_to_camera(row: &impl DbRow) -> Result<Camera, DbError> {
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::Timestamp;

    use super::*;
    use crate::Pool;
    use crate::testing::contract_tests;

    contract_tests!(
        create_get_list_round_trip,
        list_paginates_ordered_by_name,
        list_orders_names_bytewise,
        set_state_changes_state,
        update_returns_not_found_for_unknown_id,
        set_state_returns_not_found_for_unknown_id,
        duplicate_id_is_a_conflict,
        zone_override_round_trips_and_clears,
        mask_override_round_trips_independently_of_zones,
        recording_override_round_trips_and_clears,
        zone_ops_on_unknown_camera_are_not_found,
        corrupt_zones_json_is_invalid_row,
        delete_removes_row,
        a_record_round_trips_every_column,
        migration_0024_turns_low_latency_on_and_touches_nothing_else,
        a_plain_row_reads_as_defaults,
        configuration_writes_bump_the_revision_and_state_does_not,
        update_record_of_an_unknown_camera_is_not_found,
        update_record_with_a_stale_revision_is_a_conflict_and_writes_nothing,
    );

    fn make_record(name: &str) -> CameraRecord {
        let settings = CameraSettings {
            substream_url: Some(url::Url::parse("rtsp://cam.lan/sub").unwrap()),
            llhls: true,
            segment_duration_seconds: 4.0,
            ..CameraSettings::default()
        };
        CameraRecord {
            camera: make_camera(name),
            settings,
            zones: vec![ZoneConfig {
                name: "drive".into(),
                polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0]],
                ..ZoneConfig::default()
            }],
            masks: vec![MaskConfig {
                name: "tree".into(),
                polygon: vec![[0.0, 0.0], [0.5, 0.0], [0.5, 0.5]],
            }],
            credentials_sealed: Some(vec![1, 0, 255, 7]),
            config_revision: 1,
        }
    }

    /// The migration ran on the empty database already; it is run again over
    /// a camera stored as the old default left it.
    async fn migration_0024_turns_low_latency_on_and_touches_nothing_else(pool: Pool) {
        let mut record = make_record("old");
        record.settings.llhls = false;
        let repo = SqlxCameraRepo::new(pool.clone());
        repo.create_record(&record).await.unwrap();
        match pool.inner() {
            crate::pool::Inner::Sqlite(p) => {
                let sql = include_str!("../../migrations/sqlite/0024_llhls_default.sql");
                sqlx::raw_sql(sql).execute(p).await.unwrap();
            }
            crate::pool::Inner::Postgres(p) => {
                let sql = include_str!("../../migrations/postgres/0024_llhls_default.sql");
                sqlx::raw_sql(sql).execute(p).await.unwrap();
            }
        }
        record.settings.llhls = true;
        let migrated = repo.get_record(record.camera.id).await.unwrap().unwrap();
        assert_eq!(migrated.settings, record.settings);
        assert_eq!(migrated.zones, record.zones);
    }

    async fn a_record_round_trips_every_column(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool);
        let record = make_record("porch");
        repo.create_record(&record).await.unwrap();
        assert_eq!(
            repo.get_record(record.camera.id).await.unwrap(),
            Some(record.clone())
        );
        assert_eq!(
            repo.get(record.camera.id).await.unwrap(),
            Some(record.camera.clone())
        );
        assert_eq!(
            repo.get_zones(record.camera.id).await.unwrap(),
            Some(record.zones.clone())
        );
        assert!(repo.get_record(CameraId::new()).await.unwrap().is_none());
    }

    /// A row written before migration 0015, or by `create`, has NULL
    /// configuration columns: they read as the defaults, none, anonymous.
    async fn a_plain_row_reads_as_defaults(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("plain");
        repo.create(&cam).await.unwrap();
        let record = repo.get_record(cam.id).await.unwrap().unwrap();
        assert_eq!(record.settings, CameraSettings::default());
        assert!(record.zones.is_empty() && record.masks.is_empty());
        assert!(record.credentials_sealed.is_none());
        assert_eq!(record.config_revision, 1);
    }

    async fn configuration_writes_bump_the_revision_and_state_does_not(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool);
        let mut record = make_record("yard");
        let id = record.camera.id;
        repo.create_record(&record).await.unwrap();
        let revision = |repo: &SqlxCameraRepo| {
            let repo = repo.clone();
            async move { repo.get_record(id).await.unwrap().unwrap().config_revision }
        };
        repo.set_state(id, CameraState::Healthy, None)
            .await
            .unwrap();
        assert_eq!(
            revision(&repo).await,
            1,
            "a state change is not configuration"
        );

        record.settings.segment_duration_seconds = 3.0;
        record.zones.clear();
        record.credentials_sealed = None;
        assert_eq!(repo.update_record(&record).await.unwrap(), 2);
        let stored = repo.get_record(id).await.unwrap().unwrap();
        assert_eq!(stored.settings.segment_duration_seconds, 3.0);
        assert!(stored.zones.is_empty() && stored.credentials_sealed.is_none());
        assert_eq!(
            stored.camera.state,
            CameraState::Healthy,
            "update_record keeps state"
        );
        assert_eq!(
            repo.get_zones(id).await.unwrap(),
            None,
            "no zones are written as NULL"
        );

        repo.set_zones(id, Some(vec![])).await.unwrap();
        assert_eq!(revision(&repo).await, 3);
        repo.set_masks(id, None).await.unwrap();
        assert_eq!(revision(&repo).await, 4);
        let mut row = repo.get(id).await.unwrap().unwrap();
        row.name = "renamed".into();
        repo.update(&row).await.unwrap();
        assert_eq!(revision(&repo).await, 5);
        repo.set_recording(id, Some(RecordingSettings::keep_forever()))
            .await
            .unwrap();
        assert_eq!(
            revision(&repo).await,
            6,
            "recording settings are configuration"
        );

        let other = make_record("other");
        repo.create_record(&other).await.unwrap();
        let mut revisions = repo.config_revisions().await.unwrap();
        revisions.sort();
        let mut want = vec![(id, 6), (other.camera.id, 1)];
        want.sort();
        assert_eq!(revisions, want);
    }

    async fn update_record_of_an_unknown_camera_is_not_found(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool);
        assert!(matches!(
            repo.update_record(&make_record("ghost")).await.unwrap_err(),
            DbError::NotFound { .. }
        ));
    }

    /// `update_record` replaces the whole configuration only while the
    /// stored revision is still the one the record was read at: a zones,
    /// masks or credentials write in between is never silently undone.
    async fn update_record_with_a_stale_revision_is_a_conflict_and_writes_nothing(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool);
        let record = make_record("gate");
        let id = record.camera.id;
        repo.create_record(&record).await.unwrap();
        let read = repo.get_record(id).await.unwrap().unwrap();

        // Someone else writes the zones after `read` was taken.
        repo.set_zones(id, None).await.unwrap();

        let mut stale = read.clone();
        stale.camera.name = "renamed".into();
        assert!(matches!(
            repo.update_record(&stale).await.unwrap_err(),
            DbError::Conflict { .. }
        ));
        let stored = repo.get_record(id).await.unwrap().unwrap();
        assert_eq!(stored.camera.name, "gate", "a stale write changes nothing");
        assert!(stored.zones.is_empty(), "the concurrent zones write stands");
        assert_eq!(stored.config_revision, 2);

        let mut fresh = stored.clone();
        fresh.camera.name = "renamed".into();
        assert_eq!(repo.update_record(&fresh).await.unwrap(), 3);
    }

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

    async fn create_get_list_round_trip(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("front");
        repo.create(&cam).await.unwrap();
        let got = repo.get(cam.id).await.unwrap().unwrap();
        assert_eq!(got, cam);
        let listed = repo.list(50, 0).await.unwrap();
        assert_eq!(listed.len(), 1);
    }

    async fn list_paginates_ordered_by_name(pool: Pool) {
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

    /// Names sort by byte, as SQLite's `BINARY` collation does, on both
    /// backends: uppercase before lowercase, punctuation by code point. A
    /// PostgreSQL database with a linguistic default collation would sort
    /// these case-insensitively unless the column is `COLLATE "C"`.
    async fn list_orders_names_bytewise(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool);
        for name in ["b", "B", "a", "A", "_x", "a-b", "ab"] {
            repo.create(&make_camera(name)).await.unwrap();
        }
        let names: Vec<_> = repo
            .list(10, 0)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(names, vec!["A", "B", "_x", "a", "a-b", "ab", "b"]);
    }

    async fn set_state_changes_state(pool: Pool) {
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

    async fn update_returns_not_found_for_unknown_id(pool: Pool) {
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

    async fn set_state_returns_not_found_for_unknown_id(pool: Pool) {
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

    async fn duplicate_id_is_a_conflict(pool: Pool) {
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
    async fn zone_override_round_trips_and_clears(pool: Pool) {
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
    async fn mask_override_round_trips_independently_of_zones(pool: Pool) {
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

    /// Migration 0015: the recording-settings override is NULL by default,
    /// round-trips whole, clears back to NULL, and leaves the other
    /// overrides alone.
    async fn recording_override_round_trips_and_clears(pool: Pool) {
        use falcon_core::{
            ClockTime, RecordingMode, RecordingSchedule, ScheduleWindow, UtcOffset, Weekday,
        };
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("recorded");
        repo.create(&cam).await.unwrap();
        assert!(repo.get_recording(cam.id).await.unwrap().is_none());
        let settings = RecordingSettings {
            mode: RecordingMode::Events,
            schedule: RecordingSchedule {
                utc_offset: UtcOffset::from_seconds(-18_000).unwrap(),
                windows: vec![ScheduleWindow {
                    days: vec![Weekday::Saturday, Weekday::Sunday],
                    start: ClockTime::from_minutes(0).unwrap(),
                    end: ClockTime::END_OF_DAY,
                    mode: RecordingMode::Continuous,
                }],
            },
            continuous_days: 3,
            event_days: 90,
            quota_bytes: 10 << 30,
            pre_roll_seconds: 5,
            post_roll_seconds: 20,
        };
        repo.set_recording(cam.id, Some(settings.clone()))
            .await
            .unwrap();
        assert_eq!(repo.get_recording(cam.id).await.unwrap(), Some(settings));
        assert!(repo.get_zones(cam.id).await.unwrap().is_none());
        assert!(repo.get_masks(cam.id).await.unwrap().is_none());
        repo.set_recording(cam.id, None).await.unwrap();
        assert!(repo.get_recording(cam.id).await.unwrap().is_none());
        assert!(matches!(
            repo.get_recording(CameraId::new()).await.unwrap_err(),
            DbError::NotFound { .. }
        ));
        assert!(matches!(
            repo.set_recording(CameraId::new(), None).await.unwrap_err(),
            DbError::NotFound { .. }
        ));
    }

    async fn zone_ops_on_unknown_camera_are_not_found(pool: Pool) {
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
    async fn corrupt_zones_json_is_invalid_row(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool.clone());
        let cam = make_camera("corrupt");
        repo.create(&cam).await.unwrap();
        on_pool!(pool, |p| sqlx::query(
            "UPDATE cameras SET zones_json = 'not json' WHERE id = $1"
        )
        .bind(cam.id.to_string())
        .execute(p)
        .await
        .unwrap()
        .rows_affected());
        assert!(matches!(
            repo.get_zones(cam.id).await.unwrap_err(),
            DbError::InvalidRow {
                entity: "camera",
                ..
            }
        ));
    }

    async fn delete_removes_row(pool: Pool) {
        let repo = SqlxCameraRepo::new(pool);
        let cam = make_camera("c");
        repo.create(&cam).await.unwrap();
        repo.delete(cam.id).await.unwrap();
        assert!(repo.get(cam.id).await.unwrap().is_none());
    }
}
