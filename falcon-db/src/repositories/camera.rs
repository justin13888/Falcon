//! Cameras: their whole configuration (adr/0046) and lifecycle state.

mod overrides;
mod rows;
mod store;

use async_trait::async_trait;
use falcon_core::{
    CameraId, CameraSettings, CameraState, MaskConfig, RecordingSettings, ReplicaId, ZoneConfig,
};

use crate::error::DbError;
use crate::pool::Pool;
use crate::types::Camera;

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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
