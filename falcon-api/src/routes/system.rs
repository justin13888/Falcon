//! The caller, the build, discovery, camera and storage health, health
//! history and the audit log.

mod forecast;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use falcon_core::{BuildInfo, CameraId, RecordingMode, RecordingSettings};
use falcon_db::{ChunkTier, DbError, TierUsage};
use jiff::{SignedDuration, Timestamp};
use kynos::prelude::*;

use self::forecast::{Footage, Forecast, TierBytes, disk_forecast};
use super::cameras::visible_page;
use super::{MAX_LIMIT, Page};
use crate::context::ApiContext;
use crate::discovery::DiscoveryError;
use crate::error::ApiError;
use crate::security::{Admin, Caller, View, principal};
use crate::types::{
    AuditEntry, BuildIdentity, CameraFootage, CameraHealth, DiscoveredCamera, FootageWarning,
    ForecastOutcome, StorageDisk, StorageForecast, StorageHealth, SystemHealth,
};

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

/// Probes the local network for ONVIF devices.
///
/// Admin-only, because it makes the server send multicast traffic on the
/// operator's network: open to any user it would be an amplifier pointed at
/// the camera VLAN. Results are what devices broadcast about themselves;
/// `falcon discover` resolves identities and stream URIs locally, where the
/// ONVIF password lives.
#[kynos::post("/discovery")]
pub(crate) async fn discover_cameras(
    _caller: Scoped<Caller, Admin>,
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
    _caller: Scoped<Caller, View>,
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

/// Lists what each camera the caller may see is doing right now, ordered by
/// name.
///
/// Measurements are taken as they are asked for, from the memory of the
/// server recording the camera, and start again when it does or when a
/// camera's settings change: `measured_since` says when. A camera nobody
/// records has none, nor has one whose server does not answer within 3
/// seconds.
#[kynos::get("/system/camera-health")]
pub(crate) async fn camera_health(
    caller: Scoped<Caller, View>,
    Inject(api): Inject<Arc<ApiContext>>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<CameraHealth>>, ApiError> {
    let rows = visible_page(&api, &principal(caller.into_inner()), &page).await?;
    Ok(Json(
        rows.into_iter()
            .map(|camera| {
                let measured = api.camera_stats.snapshot(camera.id);
                CameraHealth::new(camera, measured)
            })
            .collect(),
    ))
}

/// How long before now the day footage growth is measured over ends. A
/// chunk's tier is decided 10 to 15 minutes after it ends (adr/0066), so by
/// then every chunk has one.
const GROWTH_LAG: SignedDuration = SignedDuration::from_hours(1);
const GROWTH_WINDOW: SignedDuration = SignedDuration::from_hours(24);
/// The least of that day a camera must have existed for its growth to mean
/// anything.
const GROWTH_MIN: SignedDuration = SignedDuration::from_hours(1);
/// Footage must reach back to within this fraction of the start of what
/// growth is measured over. Retention deletes oldest first and leaves no
/// trace, so where the start is missing the rest of the day may be too.
const GROWTH_START_FRACTION: i32 = 10;

/// Reads disk space, each camera's footage against its quota, and when
/// either is forecast to run out.
///
/// Forecasts take the last day's growth and the retention windows in force
/// now. Admin-only: it names host paths and counts every camera's footage.
/// It reads the whole footage index, so poll it slowly.
#[kynos::get("/system/storage-health")]
pub(crate) async fn storage_health(
    _caller: Scoped<Caller, Admin>,
    Inject(api): Inject<Arc<ApiContext>>,
) -> Result<Json<StorageHealth>, ApiError> {
    let now = Timestamp::now();
    let until = now - GROWTH_LAG;
    let from = until - GROWTH_WINDOW;
    let mut usage: HashMap<CameraId, Vec<TierUsage>> = HashMap::new();
    for tier in api.repositories.chunks.usage_by_tier(from, until).await? {
        usage.entry(tier.camera_id).or_default().push(tier);
    }

    let mut cameras = Vec::new();
    let mut footage = Vec::new();
    for camera in every_camera(&api).await? {
        let Some(policy) = recording_policy(&api, camera.id).await? else {
            continue;
        };
        let tiers = usage.remove(&camera.id).unwrap_or_default();
        let start = camera.created_at.max(from);
        let (continuous, event) = kept_bytes(&tiers, &policy, start, until);
        let settings = match policy {
            Policy::Swept(settings) => settings,
            Policy::Unreadable => RecordingSettings::keep_forever(),
        };
        let forecast = Footage::new(continuous, event, &settings);
        footage.push(forecast);
        let held_bytes = continuous.held.saturating_add(event.held);
        let quota_bytes = (settings.quota_bytes > 0).then_some(settings.quota_bytes);
        cameras.push(CameraFootage {
            camera_id: camera.id.as_uuid(),
            name: camera.name,
            kept_bytes: continuous.bytes.saturating_add(event.bytes),
            held_bytes,
            quota_bytes,
            bytes_per_day: continuous
                .per_day
                .zip(event.per_day)
                .map(|(continuous, event)| continuous + event),
            quota_forecast: forecast.quota_forecast().map(|f| present(f, now)),
            warnings: quota_bytes
                .filter(|quota| held_bytes > *quota)
                .map(|_| FootageWarning::HeldExceedsQuota)
                .into_iter()
                .collect(),
        });
    }

    let mut health = StorageHealth {
        disks: Vec::new(),
        min_free_bytes: None,
        disk_forecast: None,
        cameras,
    };
    if let Some(disks) = &api.disks {
        let watermark = disks.monitor.watermark_bytes();
        // Eviction keeps room on the primary's disk only (adr/0066).
        health.min_free_bytes = disks.primary.is_some().then_some(watermark);
        for disk in disks.monitor.usage() {
            let primary = disks.primary.as_ref() == Some(&disk.root);
            // The first match only: a replica may name the same root.
            if primary && health.disk_forecast.is_none() {
                let forecast = disk.space.as_ref().map_or(Forecast::Unknown, |space| {
                    disk_forecast(&footage, space.available_bytes, watermark)
                });
                health.disk_forecast = Some(present(forecast, now));
            }
            health.disks.push(StorageDisk::from(disk));
        }
    }
    Ok(Json(health))
}

async fn every_camera(api: &ApiContext) -> Result<Vec<falcon_db::Camera>, ApiError> {
    let mut cameras = Vec::new();
    let mut offset = 0;
    loop {
        let page = api.repositories.cameras.list(MAX_LIMIT, offset).await?;
        let last = page.len() < MAX_LIMIT as usize;
        cameras.extend(page);
        if last {
            return Ok(cameras);
        }
        offset += MAX_LIMIT;
    }
}

/// What retention does with a camera's footage.
enum Policy {
    Swept(RecordingSettings),
    /// Retention skips a camera whose settings it cannot read: its new
    /// chunks are never tiered, and only eviction deletes its footage.
    Unreadable,
}

/// How retention treats the camera, or `None` when it was deleted
/// meanwhile.
async fn recording_policy(api: &ApiContext, camera: CameraId) -> Result<Option<Policy>, ApiError> {
    match api.repositories.cameras.get_recording(camera).await {
        Ok(settings) => Ok(Some(Policy::Swept(
            settings.unwrap_or_else(RecordingSettings::keep_forever),
        ))),
        Err(DbError::NotFound { .. }) => Ok(None),
        Err(DbError::InvalidRow { source, .. }) => {
            tracing::warn!(camera_id = %camera, error = %source,
                "unreadable recording settings; forecasting footage kept forever");
            Ok(Some(Policy::Unreadable))
        }
        Err(e) => Err(e.into()),
    }
}

/// A camera's kept continuous and event footage, and the growth of each
/// from `start` to `until`: `None` where that is too short to tell, or where
/// retention may have deleted some of what was recorded in it.
///
/// Both the quota and eviction delete oldest first, and events only once no
/// other footage is left. So continuous footage that reaches back to `start`
/// shows neither tier was cut short, and event footage that does speaks for
/// itself alone: with no continuous footage beside it, that may all have
/// been deleted (adr/0086). Held chunks show nothing: they stay whatever is
/// deleted around them (adr/0066).
///
/// The quota counts held footage tiered `discard`, which only its hold
/// keeps, so it is added to the continuous bytes; it is no growth, since
/// nothing more of it is kept.
fn kept_bytes(
    tiers: &[TierUsage],
    policy: &Policy,
    start: Timestamp,
    until: Timestamp,
) -> (TierBytes, TierBytes) {
    let observed = until.duration_since(start);
    let reaches_back = |t: &TierUsage| {
        t.oldest_unheld_at
            .is_some_and(|at| at.duration_since(start) <= observed / GROWTH_START_FRACTION)
    };
    // Held footage from before `start` and nothing else reads as no footage
    // does: the camera records none of the tier.
    let idle = |t: &TierUsage| t.oldest_unheld_at.is_none() && t.window_bytes == 0;
    let growth = |added: u64, whole: bool| {
        (whole && observed >= GROWTH_MIN).then(|| per_day(added, observed))
    };
    let Policy::Swept(settings) = policy else {
        let sum = |of: fn(&TierUsage) -> u64| tiers.iter().map(of).fold(0, u64::saturating_add);
        let mut others = tiers.iter().filter(|t| t.tier != ChunkTier::Event);
        let whole = tiers.iter().all(idle) || others.any(reaches_back);
        let all = TierBytes {
            bytes: sum(|t| t.bytes),
            held: sum(|t| t.held_bytes),
            per_day: growth(sum(|t| t.window_bytes), whole),
        };
        let none = TierBytes {
            per_day: Some(0.0),
            ..TierBytes::default()
        };
        return (all, none);
    };
    let find = |tier| tiers.iter().find(|t| t.tier == tier);
    let bytes = |usage: Option<&TierUsage>, untouched: bool| {
        usage.map_or_else(
            || TierBytes {
                per_day: growth(0, true),
                ..TierBytes::default()
            },
            |t| TierBytes {
                bytes: t.bytes,
                held: t.held_bytes,
                per_day: growth(t.window_bytes, untouched || idle(t) || reaches_back(t)),
            },
        )
    };
    let continuous = find(ChunkTier::Continuous);
    let event = find(ChunkTier::Event);
    let discarded = find(ChunkTier::Discard).map_or(0, |t| t.held_bytes);
    let mut kept = bytes(continuous, false);
    let only_events = continuous.is_none_or(idle) && !event.is_none_or(idle);
    if only_events && keeps_continuous(settings) {
        kept.per_day = None;
    }
    kept.bytes = kept.bytes.saturating_add(discarded);
    kept.held = kept.held.saturating_add(discarded);
    (kept, bytes(event, continuous.is_some_and(reaches_back)))
}

/// Whether the camera's mode, or that of any schedule window, keeps footage
/// no event overlaps.
fn keeps_continuous(settings: &RecordingSettings) -> bool {
    let windows = settings.schedule.windows.iter().map(|w| w.mode);
    std::iter::once(settings.mode)
        .chain(windows)
        .any(|mode| mode != RecordingMode::Events)
}

#[allow(clippy::cast_precision_loss)]
fn per_day(added: u64, observed: SignedDuration) -> f64 {
    added as f64 * GROWTH_WINDOW.as_secs_f64() / observed.as_secs_f64()
}

fn present(forecast: Forecast, now: Timestamp) -> StorageForecast {
    let (outcome, fills_at) = match forecast {
        Forecast::Unknown => (ForecastOutcome::Unknown, None),
        Forecast::Stable => (ForecastOutcome::Stable, None),
        Forecast::Full => (ForecastOutcome::Full, None),
        Forecast::Fills(days) => {
            let at = SignedDuration::try_from_secs_f64(days * GROWTH_WINDOW.as_secs_f64())
                .ok()
                .and_then(|d| now.checked_add(d).ok());
            (ForecastOutcome::Fills, at)
        }
    };
    StorageForecast { outcome, fills_at }
}

/// Lists administrative actions, newest first.
#[kynos::get("/audit-log")]
pub(crate) async fn audit_log(
    _caller: Scoped<Caller, Admin>,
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
