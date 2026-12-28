//! What the API's handlers run against.
//!
//! [`ApiContext`] bundles the dependencies (repositories, the face matcher,
//! the camera runtime, discovery, the event feed); [`Api`] is the Kynos
//! context built over it, which also knows how to verify a token.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{
    AlertNotifier, CameraId, CameraStats, ClipExporter, EventDescriptions, FaceMemory, PortError,
    PushServer, RuntimeSettings, StillRow, StillStore,
};
use falcon_db::{CameraRecord, Repositories};
use falcon_storage::{CredentialSealer, DiskMonitor};
use falcon_vision::{FaceEnroller, FaceMatcher};
use jiff::Timestamp;
use kynos::di::Provides;
use kynos::security::Authenticates;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::auth::Authn;
use crate::camera_check::CameraChecker;
use crate::copies::Copies;
use crate::discovery::DiscoveryBackend;
use crate::journal::JournalFeed;
use crate::security::{BearerAuth, SessionCookie};

/// Applying a committed change to the running server failed. The message
/// reaches the client as the problem's `detail`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct CameraLifecycleError(pub String);

/// The camera operations' bridge to the server's reconciler (adr/0046):
/// each hook is called **after the write commits** and returns once the
/// running camera matches the stored one. A camera that fails to build is
/// left stored and marked unhealthy; the error says why.
#[async_trait]
pub trait CameraLifecycle: Send + Sync {
    /// The camera's stored configuration was created or changed: start it,
    /// or rebuild its running chain (a recording boundary, not a data
    /// loss).
    async fn camera_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError>;
    /// The camera was deleted: stop its chain and release its resources.
    async fn camera_removed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError>;
}

/// The settings operation's bridge to the server (adr/0046): rebuild the
/// runtime on newly saved settings.
#[async_trait]
pub trait SettingsLifecycle: Send + Sync {
    /// `settings` were saved: rebuild the models, analysis and cameras on
    /// them. Resolves once the new runtime serves, or with the reason it
    /// could not start, by which time the previous settings run again and
    /// are stored again over `settings`. The implementation does both
    /// whether or not the caller still waits.
    async fn settings_changed(&self, settings: RuntimeSettings)
    -> Result<(), CameraLifecycleError>;
}

/// Inert [`CameraLifecycle`] and [`SettingsLifecycle`] for tests and tools
/// that exercise the API without a running camera runtime.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCameraLifecycle;

#[async_trait]
impl CameraLifecycle for NoopCameraLifecycle {
    async fn camera_changed(&self, _camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
    async fn camera_removed(&self, _camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
}

#[async_trait]
impl SettingsLifecycle for NoopCameraLifecycle {
    async fn settings_changed(
        &self,
        _settings: RuntimeSettings,
    ) -> Result<(), CameraLifecycleError> {
        Ok(())
    }
}

/// A frame of a camera's main stream, as a JPEG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub jpeg: Bytes,
    /// When the frame was received.
    pub captured_at: Timestamp,
}

/// Why a camera's snapshot could not be made. The message reaches the
/// client as the problem's `detail`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("the camera is not running or has sent no keyframe recently")]
    NoKeyframe,
    #[error("other snapshots are being made; try again shortly")]
    Busy,
    /// Named by its codec: Falcon decodes only H.264 (adr/0013).
    #[error(
        "the camera's main stream is {0}, and snapshots are made only of H.264; \
         with an H.264 substream_url and detection on, /api/stills has its stills"
    )]
    UnsupportedCodec(&'static str),
    #[error("the main stream's latest keyframe could not be decoded")]
    Undecodable,
}

/// Makes a JPEG of a camera's main stream when asked (adr/0065).
#[async_trait]
pub trait SnapshotSource: Send + Sync {
    /// The camera's latest main-stream keyframe, masked, at full size.
    async fn snapshot(&self, camera_id: CameraId) -> Result<Snapshot, SnapshotError>;
}

#[async_trait]
impl SnapshotSource for NoopCameraLifecycle {
    async fn snapshot(&self, _camera_id: CameraId) -> Result<Snapshot, SnapshotError> {
        Err(SnapshotError::NoKeyframe)
    }
}

/// Why a camera could not be talked to. The message reaches the client as
/// the problem's `detail`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TalkError {
    #[error("somebody else is talking to this camera; try again when they are done")]
    Busy,
    /// Nothing Falcon can send to, and why.
    #[error("this camera cannot be talked to: {0}")]
    Unsupported(String),
    #[error("the camera did not take the call")]
    Unreachable,
    #[error("the audio ended before all of it was played")]
    Interrupted,
    /// Falcon could not make out how to reach the camera from what it has
    /// stored. The cause is logged where it is found and not told.
    #[error("internal error")]
    Internal,
}

/// A camera's speaker, taken until this is dropped.
#[async_trait]
pub trait Talker: Send {
    /// Play `speech`, 16-bit mono at 8 kHz, resolving once the camera was
    /// sent all of it. Dropping the future stops the audio.
    async fn say(self: Box<Self>, speech: &[i16]) -> Result<(), TalkError>;
}

/// Opens cameras' speakers, each to one talker at a time (adr/0082).
#[async_trait]
pub trait Talkback: Send + Sync {
    /// Take the camera's speaker. Whether the camera allows it is the
    /// caller's to check.
    async fn open(&self, camera: &CameraRecord) -> Result<Box<dyn Talker>, TalkError>;
}

#[async_trait]
impl Talkback for NoopCameraLifecycle {
    async fn open(&self, _camera: &CameraRecord) -> Result<Box<dyn Talker>, TalkError> {
        Err(TalkError::Unsupported("no camera is running".to_owned()))
    }
}

/// What to look for in the thumbnails of events (adr/0081).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventQuery {
    pub text: String,
    /// Only these cameras'; `None` is every camera's.
    pub cameras: Option<Vec<CameraId>>,
    /// Only thumbnails taken at or after this instant.
    pub since: Option<Timestamp>,
    /// Only thumbnails taken before this instant.
    pub until: Option<Timestamp>,
    /// Most matches to return.
    pub limit: u32,
}

/// A thumbnail, and its similarity to the text from -1 to 1.
#[derive(Debug, Clone, PartialEq)]
pub struct EventMatch {
    pub score: f32,
    pub still: StillRow,
}

/// Finds events by what their thumbnails show (adr/0081).
#[async_trait]
pub trait EventSearcher: Send + Sync {
    /// The thumbnails nearest to the text, best first.
    async fn search(&self, query: &EventQuery) -> Result<Vec<EventMatch>, PortError>;
}

/// The disks footage is stored on.
#[derive(Debug, Clone)]
pub struct StorageDisks {
    pub monitor: Arc<DiskMonitor>,
    /// The monitored root every chunk is written to: the primary backend's,
    /// when that is a filesystem.
    pub primary: Option<PathBuf>,
}

/// The dependencies API handlers read.
pub struct ApiContext {
    pub repositories: Repositories,
    /// Absolute URL prefix for client-facing URLs (the HLS playlists a
    /// camera's live and timeline resources point at).
    pub public_origin: Url,
    /// Face-match index. Enrolling or deleting a face calls
    /// [`FaceMatcher::refresh`] after committing, so the change is visible to
    /// matching without a restart.
    pub matcher: Arc<dyn FaceMatcher>,
    /// Embeds the faces in enrolled photos (adr/0073). `None` while face
    /// recognition is off or one of its models is missing.
    pub enroller: Option<Arc<FaceEnroller>>,
    /// The kept faces nobody is assigned to (adr/0074); empty while keeping
    /// them is off.
    pub face_memory: Arc<dyn FaceMemory>,
    /// The server's reconciler, driven after each camera write commits.
    pub camera_lifecycle: Arc<dyn CameraLifecycle>,
    /// Rebuilds the runtime after a settings write commits.
    pub settings_lifecycle: Arc<dyn SettingsLifecycle>,
    /// Seals camera credentials under the master key (adr/0046).
    pub credentials: CredentialSealer,
    /// WS-Discovery behind `POST /api/discovery`.
    pub discovery: Arc<dyn DiscoveryBackend>,
    /// The camera doctor behind `POST /api/camera-checks` (adr/0078).
    pub camera_checker: Arc<dyn CameraChecker>,
    /// Live journal entries for the event stream (adr/0033).
    pub feed: JournalFeed,
    /// Clip export: inline clips and export jobs (adr/0042).
    pub exports: Arc<dyn ClipExporter>,
    /// Sends test notifications through the alert engine (adr/0072).
    pub alerts: Arc<dyn AlertNotifier>,
    /// The key browsers subscribe to alerts with (adr/0094).
    pub push: Arc<dyn PushServer>,
    /// What each running camera is doing (adr/0067).
    pub camera_stats: CameraStats,
    /// The downloads under way, each audited once (adr/0095).
    pub copies: Copies,
    /// Reads the still frames analysis stored (adr/0065).
    pub stills: Arc<dyn StillStore>,
    /// Makes snapshots of the main streams of running cameras.
    pub snapshots: Arc<dyn SnapshotSource>,
    /// Talks through the speakers of cameras.
    pub talkback: Arc<dyn Talkback>,
    /// What events show, in a sentence each (adr/0083).
    pub descriptions: Arc<dyn EventDescriptions>,
    /// Searches events in words. `None` while search is off or one of its
    /// models is missing.
    pub event_search: Option<Arc<dyn EventSearcher>>,
    /// `None` when no storage backend is a filesystem.
    pub disks: Option<StorageDisks>,
    /// Cancelled at shutdown; ends every open event stream so the host's
    /// graceful drain is not held open by a connection that never finishes.
    pub shutdown: CancellationToken,
    /// Resolves credentials, issues the first-run setup token and holds the
    /// login limiter (adr/0005).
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
