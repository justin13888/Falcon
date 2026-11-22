//! GraphQL execution context.
//!
//! Bundles the dependencies the resolvers need (repositories, event bus,
//! HLS registry, public origin URL) into a single value so resolvers can
//! pull what they need via `ctx.data::<T>()`.

use std::sync::Arc;

use async_graphql::ErrorExtensions;
use async_trait::async_trait;
use falcon_core::{CameraId, EventBus};
use falcon_db::{Camera, Repositories};
use falcon_live::HlsRegistry;
use falcon_vision::FaceMatcher;
use url::Url;

use crate::auth::User;
use crate::discovery::DiscoveryBackend;
use crate::ptz::PtzBackend;

/// A camera lifecycle hook failed: the DB write went through but the runtime
/// chain could not be started / rebuilt / torn down. The message is surfaced
/// verbatim as the GraphQL field error.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct CameraLifecycleError(pub String);

/// The camera mutations' bridge to the composition root's runtime camera
/// registry (server/wiring.md runtime lifecycle): each hook is called **after
/// the mutation's DB write commits** and must start, rebuild, or tear down
/// that camera's supervised task chain live. The server implements this over
/// its `CameraRegistry`; tests use [`NoopCameraLifecycle`].
#[async_trait]
pub trait CameraLifecycle: Send + Sync {
    /// `addCamera` committed `camera`: start its chain. An error means the
    /// chain never started; the mutation compensates by deleting the row and
    /// surfacing the error.
    async fn camera_added(&self, camera: &Camera) -> Result<(), CameraLifecycleError>;
    /// `updateCamera` committed the new `camera` row: tear the old chain down
    /// and rebuild it from the updated row (a recording boundary, not a data
    /// loss — stream/recording.md).
    async fn camera_updated(&self, camera: &Camera) -> Result<(), CameraLifecycleError>;
    /// `removeCamera` deleted the row: cancel the chain, await it, and release
    /// its resources (HLS assembler, keyframe broadcaster, CV registration).
    async fn camera_removed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError>;
    /// `setCameraZones` / `clearCameraZones` committed a new `zones_json`
    /// value: rebuild the camera's running chain so the motion gate picks
    /// the new zones up without a restart (a recording boundary, exactly
    /// like `camera_updated`). A camera with no running chain is a no-op —
    /// the persisted zones apply at its next start.
    async fn camera_zones_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError>;
}

/// Inert [`CameraLifecycle`] for tests and tools that exercise the GraphQL
/// schema without a running camera runtime.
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
}

/// Mutable dependencies available to GraphQL resolvers.
#[derive(Clone)]
pub struct GraphQLContext {
    pub repositories: Repositories,
    pub event_bus: Arc<dyn EventBus>,
    pub hls_registry: HlsRegistry,
    /// Absolute URL prefix to use when materializing client-facing URLs
    /// (e.g. `liveStream(cameraId)`).
    pub public_origin: Url,
    /// Face-match index. The `enrollFace` / `deleteFaceIdentity` mutations
    /// call [`FaceMatcher::refresh`] on this handle after committing so a
    /// just-enrolled (or just-deleted) identity is visible to matching without
    /// a restart (cv/face.md freshness contract).
    pub matcher: Arc<dyn FaceMatcher>,
    /// Runtime camera registry handle. The camera mutations call it after
    /// their DB write commits so an added / updated / removed camera takes
    /// effect live instead of waiting for a restart (server/wiring.md).
    pub camera_lifecycle: Arc<dyn CameraLifecycle>,
    /// PTZ command backend. The PTZ mutations and the `ptzPresets` query
    /// translate onto it; the server implements it over the ONVIF client
    /// (api/graphql.md PTZ, stream/onvif.md); tests use a stub or
    /// [`crate::NoPtzBackend`].
    pub ptz: Arc<dyn PtzBackend>,
    /// WS-Discovery backend behind the `discoverCameras` query; the server
    /// implements it over `falcon_ingest::discovery`, tests use
    /// [`crate::NoDiscovery`].
    pub discovery: Arc<dyn DiscoveryBackend>,
    /// The config file's per-camera zone lists (`cameras.<label>.zones`),
    /// snapshotted at boot — configuration is immutable for the process
    /// lifetime (configuration.md A1). `Camera.zones` falls back to this
    /// when the camera has no `zones_json` override
    /// (stream/recording.md precedence rule); cameras absent from the map
    /// (runtime-added) have no config zones.
    pub config_zones: Arc<std::collections::HashMap<CameraId, Vec<falcon_core::ZoneConfig>>>,
}

impl std::fmt::Debug for GraphQLContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphQLContext")
            .field("public_origin", &self.public_origin.as_str())
            .finish_non_exhaustive()
    }
}

impl GraphQLContext {
    /// The authenticated user attached to the current request, if any.
    /// Resolvers that require a user should call [`require_user`] instead.
    pub fn current_user<'a>(ctx: &'a async_graphql::Context<'_>) -> Option<&'a User> {
        ctx.data::<User>().ok()
    }
}

/// Convenience for resolvers: returns the authenticated user or a
/// `Forbidden`-shaped error.
pub fn require_user<'a>(
    ctx: &'a async_graphql::Context<'_>,
) -> Result<&'a User, async_graphql::Error> {
    ctx.data::<User>().map_err(|_| {
        async_graphql::Error::new("authentication required")
            .extend_with(|_, e| e.set("code", "UNAUTHENTICATED"))
    })
}

/// Convenience: assert the user has a role.
pub fn require_role(
    ctx: &async_graphql::Context<'_>,
    role: &str,
) -> Result<(), async_graphql::Error> {
    let user = require_user(ctx)?;
    if user.has_role(role) {
        Ok(())
    } else {
        Err(async_graphql::Error::new(format!("role `{role}` required"))
            .extend_with(|_, e| e.set("code", "FORBIDDEN")))
    }
}
