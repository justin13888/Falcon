//! The caller, the build, discovery, health history and the audit log.

use std::sync::Arc;
use std::time::Duration;

use falcon_core::BuildInfo;
use kynos::prelude::*;

use super::Page;
use crate::context::ApiContext;
use crate::discovery::DiscoveryError;
use crate::error::ApiError;
use crate::security::{Admin, FalconToken};
use crate::types::{AuditEntry, BuildIdentity, DiscoveredCamera, Me, SystemHealth};

/// How long a discovery probe listens when the request does not say.
/// WS-Discovery replies trickle in with no "that's everyone" signal, so the
/// window is the whole stopping condition.
const DISCOVERY_DEFAULT_TIMEOUT_SECS: u32 = 4;
/// The longest a probe may listen: it holds the request open throughout.
const DISCOVERY_MAX_TIMEOUT_SECS: u32 = 30;

/// How long a discovery probe listens.
#[derive(Debug, Default, Schema, QueryParams)]
pub(crate) struct DiscoveryQuery {
    /// Seconds to listen for replies: 4 when absent, clamped to `1..=30`.
    pub timeout_seconds: Option<u32>,
}

/// The authenticated caller.
#[kynos::get("/me")]
pub(crate) async fn me(Auth(user): Auth<FalconToken>) -> Json<Me> {
    Json(Me::from(user))
}

/// Probes the local network for ONVIF devices.
///
/// Admin-only, because it makes the server send multicast traffic on the
/// operator's network: open to any user it would be an amplifier pointed at
/// the camera VLAN. Results are what devices broadcast about themselves;
/// `falcon discover` resolves identities and stream URIs locally, where the
/// ONVIF password lives.
#[kynos::post("/discovery")]
pub(crate) async fn discover_cameras(
    _caller: Scoped<FalconToken, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(query): Query<DiscoveryQuery>,
) -> Result<Json<Vec<DiscoveredCamera>>, ApiError> {
    let seconds = query
        .timeout_seconds
        .unwrap_or(DISCOVERY_DEFAULT_TIMEOUT_SECS)
        .clamp(1, DISCOVERY_MAX_TIMEOUT_SECS);
    let devices = api
        .discovery
        .discover(Duration::from_secs(u64::from(seconds)))
        .await
        .map_err(|e| match e {
            DiscoveryError::Unavailable => {
                ApiError::Unavailable("discovery is not available".into())
            }
            DiscoveryError::Probe(msg) => ApiError::internal("discovery probe", &msg),
        })?;
    Ok(Json(
        devices.into_iter().map(DiscoveredCamera::from).collect(),
    ))
}

/// Lists recorded health and operational messages, newest first.
#[kynos::get("/system/health-events")]
pub(crate) async fn system_health(
    Auth(_user): Auth<FalconToken>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<SystemHealth>>, ApiError> {
    let rows = api
        .repositories
        .system_events
        .list(None, None, page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(SystemHealth::from).collect()))
}

/// Lists administrative actions, newest first.
#[kynos::get("/audit-log")]
pub(crate) async fn audit_log(
    _caller: Scoped<FalconToken, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<AuditEntry>>, ApiError> {
    let rows = api
        .repositories
        .audit
        .list(None, None, page.limit(), page.offset())
        .await?;
    Ok(Json(rows.into_iter().map(AuditEntry::from).collect()))
}

/// The running build, its licence, and where to get its source.
///
/// Deliberately unauthenticated: Falcon is AGPL-3.0-only and reached over a
/// network, so section 13 requires offering a remote user the source of the
/// version they use, and an offer that demands credentials is not one. It
/// exposes no configuration, camera or deployment detail.
#[kynos::get("/version")]
pub(crate) async fn version() -> Json<BuildIdentity> {
    Json(BuildIdentity::from(BuildInfo::current()))
}
