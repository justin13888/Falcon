//! Where retention reads each camera's recording settings, every sweep, so
//! a change through the API applies without a restart (adr/0043).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::{CameraId, RecordingSettings};
use falcon_db::{CameraRepo, DbError};
use tracing::warn;

/// The cameras retention sweeps and the settings each is swept by.
#[async_trait]
pub trait RecordingPolicies: Send + Sync + 'static {
    async fn current(&self) -> Result<Vec<(CameraId, RecordingSettings)>, DbError>;
}

/// A fixed list: tests and tools.
#[derive(Debug, Clone, Default)]
pub struct StaticPolicies(pub Vec<(CameraId, RecordingSettings)>);

#[async_trait]
impl RecordingPolicies for StaticPolicies {
    async fn current(&self) -> Result<Vec<(CameraId, RecordingSettings)>, DbError> {
        Ok(self.0.clone())
    }
}

/// Every camera row, each swept by its effective settings: the API
/// override in `cameras.recording_json` when set, else the config file's
/// `cameras.<label>.recording`, else, for a camera added through the API,
/// [`RecordingSettings::keep_forever`].
pub struct CameraRecordingPolicies {
    cameras: Arc<dyn CameraRepo>,
    config: HashMap<CameraId, RecordingSettings>,
}

/// Camera rows read per page.
const PAGE: u32 = 500;

impl CameraRecordingPolicies {
    #[must_use]
    pub fn new(cameras: Arc<dyn CameraRepo>, config: HashMap<CameraId, RecordingSettings>) -> Self {
        Self { cameras, config }
    }
}

impl std::fmt::Debug for CameraRecordingPolicies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraRecordingPolicies")
            .field("config_cameras", &self.config.len())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl RecordingPolicies for CameraRecordingPolicies {
    async fn current(&self) -> Result<Vec<(CameraId, RecordingSettings)>, DbError> {
        let mut out = Vec::new();
        let mut offset = 0;
        loop {
            let page = self.cameras.list(PAGE, offset).await?;
            let len = page.len();
            for camera in page {
                let settings = match self.cameras.get_recording(camera.id).await {
                    Ok(Some(settings)) => settings,
                    Ok(None) => self
                        .config
                        .get(&camera.id)
                        .cloned()
                        .unwrap_or_else(RecordingSettings::keep_forever),
                    // Deleted between the list and the read.
                    Err(DbError::NotFound { .. }) => continue,
                    // An override that no longer parses is skipped, never
                    // guessed at: retention deletes nothing of this camera
                    // until it is fixed.
                    Err(e) => {
                        warn!(camera_id = %camera.id, error = %e,
                            "unreadable recording settings; retention skips the camera");
                        continue;
                    }
                };
                out.push((camera.id, settings));
            }
            if len < PAGE as usize {
                return Ok(out);
            }
            offset += PAGE;
        }
    }
}
