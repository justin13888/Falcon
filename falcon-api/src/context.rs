//! What the API's handlers run against.
//!
//! [`ApiContext`] bundles the dependencies (repositories, the face matcher,
//! the camera runtime, discovery, the event feed); [`Api`] is the Kynos
//! context built over it, which also knows how to verify a token.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::{
    AlertNotifier, CameraId, ClipExporter, MaskConfig, RecordingSettings, ZoneConfig,
};
use falcon_db::{Camera, Repositories};
use falcon_vision::FaceMatcher;
use kynos::di::Provides;
use kynos::security::Authenticates;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::auth::Authn;
use crate::discovery::DiscoveryBackend;
use crate::journal::JournalFeed;
use crate::security::{BearerAuth, SessionCookie};

/// A camera lifecycle hook failed: the DB write went through but the runtime
/// chain could not be started, rebuilt or torn down. The message reaches the
/// client as the problem's `detail`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct CameraLifecycleError(pub String);

/// The camera operations' bridge to the composition root's runtime camera
/// registry (server/wiring.md runtime lifecycle): each hook is called **after
/// the operation's DB write commits** and must start, rebuild, or tear down
/// that camera's supervised task chain live. The server implements this over
/// its `CameraRegistry`; tests use [`NoopCameraLifecycle`].
#[async_trait]
pub trait CameraLifecycle: Send + Sync {
    /// `POST /api/cameras` committed `camera`: start its chain. An error
    /// means the chain never started; the operation compensates by deleting
    /// the row and answering the error.
    async fn camera_added(&self, camera: &Camera) -> Result<(), CameraLifecycleError>;
    /// `PATCH /api/cameras/{id}` committed the new `camera` row: tear the old
    /// chain down and rebuild it from the updated row (a recording boundary,
    /// not a data loss — stream/recording.md).
    async fn camera_updated(&self, camera: &Camera) -> Result<(), CameraLifecycleError>;
    /// `DELETE /api/cameras/{id}` deleted the row: cancel the chain, await
    /// it, and release its resources.
    async fn camera_removed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError>;
    /// The camera's `zones_json` or `masks_json` override was set or
    /// cleared: rebuild the running chain so the motion gate and analysis
    /// pick the new zones and masks up without a restart (a recording
    /// boundary, exactly like `camera_updated`). A camera with no running
    /// chain is a no-op — the persisted values apply at its next start.
    async fn camera_zones_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError>;
    /// The camera's `recording_json` override was set or cleared (adr/0044):
    /// rebuild the running chain so its motion gate follows the mode. A
    /// camera with no running chain is a no-op.
    async fn camera_recording_changed(
        &self,
        camera_id: CameraId,
    ) -> Result<(), CameraLifecycleError>;
}

/// Inert [`CameraLifecycle`] for tests and tools that exercise the API
/// without a running camera runtime.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCameraLifecycle;

#[async_trait]
impl CameraLifecycle for NoopCameraLifecycle {
    async fn camera_added(&self, _camera: &Camera) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
    async fn camera_updated(&self, _camera: &Camera) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
    async fn camera_removed(&self, _camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
    async fn camera_zones_changed(&self, _camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
    async fn camera_recording_changed(
        &self,
        _camera_id: CameraId,
    ) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
}

/// The dependencies API handlers read.
pub struct ApiContext {
    pub repositories: Repositories,
    /// Absolute URL prefix for client-facing URLs (the HLS playlists a
    /// camera's live and timeline resources point at).
    pub public_origin: Url,
    /// Face-match index. Enrolling or deleting a face calls
    /// [`FaceMatcher::refresh`] after committing, so the change is visible to
    /// matching without a restart (cv/face.md freshness contract).
    pub matcher: Arc<dyn FaceMatcher>,
    /// Runtime camera registry handle, driven after each camera write
    /// commits (server/wiring.md).
    pub camera_lifecycle: Arc<dyn CameraLifecycle>,
    /// WS-Discovery behind `POST /api/discovery`.
    pub discovery: Arc<dyn DiscoveryBackend>,
    /// The config file's per-camera zone lists, snapshotted at boot
    /// (configuration.md A1). A camera's effective zones fall back to these
    /// when it has no `zones_json` override (stream/recording.md).
    pub config_zones: Arc<HashMap<CameraId, Vec<ZoneConfig>>>,
    /// The config file's per-camera analysis masks, snapshotted at boot: a
    /// camera's effective masks fall back to these when it has no
    /// `masks_json` override (adr/0038).
    pub config_masks: Arc<HashMap<CameraId, Vec<MaskConfig>>>,
    /// The config file's per-camera recording settings, snapshotted at
    /// boot: a camera's effective settings fall back to these when it has
    /// no `recording_json` override (adr/0044).
    pub config_recording: Arc<HashMap<CameraId, RecordingSettings>>,
    /// Live journal entries for the event stream (adr/0033).
    pub feed: JournalFeed,
    /// Clip export: inline clips and export jobs (adr/0042).
    pub exports: Arc<dyn ClipExporter>,
    /// Sends test notifications through the alert engine (adr/0043).
    pub alerts: Arc<dyn AlertNotifier>,
    /// Cancelled at shutdown; ends every open event stream so the host's
    /// graceful drain is not held open by a connection that never finishes.
    pub shutdown: CancellationToken,
    /// Resolves credentials, and holds the login limiter and the first-run
    /// setup token (adr/0005).
    pub auth: Authn,
}

impl std::fmt::Debug for ApiContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiContext")
            .field("public_origin", &self.public_origin.as_str())
            .finish_non_exhaustive()
    }
}

/// The Kynos context every operation runs against.
#[derive(Clone, Debug)]
pub struct Api {
    context: Arc<ApiContext>,
    authn: Authn,
}

impl Api {
    #[must_use]
    pub fn new(context: ApiContext) -> Self {
        let authn = context.auth.clone();
        Self {
            context: Arc::new(context),
            authn,
        }
    }

    /// The dependencies behind this context.
    #[must_use]
    pub fn context(&self) -> &Arc<ApiContext> {
        &self.context
    }
}

impl Provides<Arc<ApiContext>> for Api {
    fn provide(&self) -> Arc<ApiContext> {
        Arc::clone(&self.context)
    }
}

impl Authenticates<BearerAuth> for Api {
    type Authenticator = Authn;

    fn authenticator(&self) -> &Self::Authenticator {
        &self.authn
    }
}

impl Authenticates<SessionCookie> for Api {
    type Authenticator = Authn;

    fn authenticator(&self) -> &Self::Authenticator {
        &self.authn
    }
}
