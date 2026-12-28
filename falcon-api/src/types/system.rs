//! The caller, the build, camera and storage health, the audit log and
//! network discovery.

use falcon_core::{BuildInfo, CameraSnapshot};
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::CameraState;
use super::settings::wide;
use crate::discovery::DiscoveredDeviceInfo;

/// A component's health.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Up,
    Degraded,
    Down,
}

impl From<falcon_core::HealthStatus> for HealthStatus {
    fn from(s: falcon_core::HealthStatus) -> Self {
        match s {
            falcon_core::HealthStatus::Up => Self::Up,
            falcon_core::HealthStatus::Degraded => Self::Degraded,
            falcon_core::HealthStatus::Down => Self::Down,
        }
    }
}

/// The running build, and where to get its source (AGPL-3.0 section 13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct BuildIdentity {
    pub version: String,
    /// The git revision built from, when the build recorded one.
    pub revision: Option<String>,
    /// SPDX licence identifier.
    pub license: String,
    /// Where to obtain the Corresponding Source of this version.
    pub source_url: String,
}

impl From<BuildInfo> for BuildIdentity {
    fn from(b: BuildInfo) -> Self {
        Self {
            version: b.version.to_owned(),
            revision: b.revision.map(str::to_owned),
            license: b.license.to_owned(),
            source_url: b.source_url.to_owned(),
        }
    }
}

/// What one camera is doing right now. Every measurement is null while this
/// server is not running the camera.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraHealth {
    pub camera_id: Uuid,
    pub name: String,
    pub state: CameraState,
    pub state_detail: Option<String>,
    /// When measuring began: the server's start, or the camera's last
    /// settings change.
    pub measured_since: Option<Timestamp>,
    /// Bits per second of the main stream's video and audio, averaged over
    /// 10 seconds; null while the camera is not connected.
    pub bitrate_bps: Option<f64>,
    /// Video frames per second of the main stream, averaged like
    /// `bitrate_bps`.
    pub fps: Option<f64>,
    pub gaps: Option<CameraGaps>,
    /// End of the newest footage recorded since `measured_since`.
    pub last_footage_at: Option<Timestamp>,
    /// From a frame's arrival to the end of its decode for analysis, over
    /// the last minute; null when none was decoded.
    pub decoder_lag: Option<Latency>,
    /// From handing a frame to object detection to its result, over the
    /// last minute; null when none was inferred, as in a still scene.
    pub inference_latency: Option<Latency>,
    /// How often frames are analysed; null while analysis is not running
    /// for the camera.
    pub analysis_rate: Option<AnalysisRate>,
    /// Seconds the camera's own clock is ahead of the server's, negative
    /// when behind, to within the network's delay. Footage is stamped with
    /// the server's; the camera's is what it draws on the picture. Null when
    /// the camera is not connected, says no time, or is over a year off.
    pub clock_offset_seconds: Option<f64>,
}

impl CameraHealth {
    pub(crate) fn new(camera: falcon_db::Camera, measured: Option<CameraSnapshot>) -> Self {
        let measured = measured.as_ref();
        let stream = measured.and_then(|m| m.stream);
        Self {
            camera_id: camera.id.as_uuid(),
            name: camera.name,
            state: camera.state.into(),
            state_detail: camera.state_detail,
            measured_since: measured.map(|m| m.since),
            bitrate_bps: stream.map(|s| s.bits_per_second),
            fps: stream.map(|s| s.frames_per_second),
            gaps: measured.map(|m| m.gaps.into()),
            last_footage_at: measured.and_then(|m| m.last_footage_at),
            decoder_lag: measured.and_then(|m| m.decoder_lag).map(Latency::from),
            inference_latency: measured
                .and_then(|m| m.inference_latency)
                .map(Latency::from),
            analysis_rate: measured
                .and_then(|m| m.analysis_rate)
                .map(AnalysisRate::from),
            clock_offset_seconds: measured
                .and_then(|m| m.clock_ahead)
                .map(|ahead| ahead.as_secs_f64()),
        }
    }
}

/// Holes of more than a second in a camera's recorded footage, over the 24
/// hours after each ended and never before `measured_since`. Up to 30
/// seconds from `measured_since` to the first footage is connecting, not a
/// gap.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraGaps {
    pub count: u32,
    pub total_seconds: f64,
    /// Nothing has been recorded for over 30 seconds: the last gap counted
    /// has not ended.
    pub ongoing: bool,
}

impl From<falcon_core::GapSummary> for CameraGaps {
    fn from(g: falcon_core::GapSummary) -> Self {
        Self {
            count: g.count,
            total_seconds: g.total.as_secs_f64(),
            ongoing: g.open,
        }
    }
}

/// A latency's mean and 95th percentile.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Schema)]
pub struct Latency {
    pub mean_seconds: f64,
    pub p95_seconds: f64,
}

impl From<falcon_core::LatencySummary> for Latency {
    fn from(l: falcon_core::LatencySummary) -> Self {
        Self {
            mean_seconds: l.mean.as_secs_f64(),
            p95_seconds: l.p95.as_secs_f64(),
        }
    }
}

/// The rate a camera's frames are analysed at now. It is lowered in steps
/// while results come later than `detection.analysis_lag_threshold`, and
/// restored once they are prompt; recording is unaffected.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Schema)]
pub struct AnalysisRate {
    /// Frames a second the camera's analysis stream is sampled at;
    /// `detection.analysis_fps` unless lowered.
    pub fps: f64,
    /// How many steps the rate is lowered by; 0 at the configured rate.
    pub shed_steps: u32,
}

impl From<falcon_core::AnalysisRate> for AnalysisRate {
    fn from(r: falcon_core::AnalysisRate) -> Self {
        Self {
            fps: wide(r.fps),
            shed_steps: r.shed_steps,
        }
    }
}

/// Disk space, and each camera's footage against its quota.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct StorageHealth {
    /// Every filesystem storage root, sampled once a minute; empty when all
    /// footage goes to object storage.
    pub disks: Vec<StorageDisk>,
    /// Free space below which the oldest footage no hold keeps is evicted:
    /// `storage.evict_horizon` of recording at the cameras' current write
    /// rate, and never less than `storage.disk_min_free_bytes`. With
    /// `storage.disk_evict_enabled` off it is the latter, and the disk goes
    /// on filling. Null when the primary storage is not a disk: nothing is
    /// evicted to keep room on a fallback's or a replica's.
    pub min_free_bytes: Option<u64>,
    /// When the primary disk's free space reaches `min_free_bytes`; null
    /// when the primary storage is not a disk.
    pub disk_forecast: Option<StorageForecast>,
    /// Every camera, ordered by name.
    pub cameras: Vec<CameraFootage>,
}

/// One filesystem storage root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct StorageDisk {
    pub path: String,
    /// Null, with `error` set, when the disk could not be read.
    pub total_bytes: Option<u64>,
    pub available_bytes: Option<u64>,
    pub error: Option<String>,
}

impl From<falcon_storage::DiskUsage> for StorageDisk {
    fn from(d: falcon_storage::DiskUsage) -> Self {
        let space = d.space.as_ref().ok();
        Self {
            path: d.root.display().to_string(),
            total_bytes: space.map(|s| s.total_bytes),
            available_bytes: space.map(|s| s.available_bytes),
            error: d.space.err(),
        }
    }
}

/// One camera's footage and its quota.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraFootage {
    pub camera_id: Uuid,
    pub name: String,
    /// Footage retention decided to keep. The latest quarter of an hour or
    /// so is not decided yet and not counted, except for a camera whose
    /// recording settings cannot be read: retention skips it, so all its
    /// footage stays and is counted.
    pub kept_bytes: u64,
    /// The part of `kept_bytes` a hold keeps, a running export's included.
    /// It counts towards the quota but is never deleted for it.
    pub held_bytes: u64,
    /// Null when the camera has no quota.
    pub quota_bytes: Option<u64>,
    /// Footage kept a day, measured over the last one. Null until the
    /// camera has about two hours of history, and where the footage still
    /// held does not reach back over that day: deleting it, for the quota
    /// or for disk space, may have taken part of what was recorded. Null
    /// too where only event footage is left of a camera that also keeps
    /// other footage, which is deleted first.
    pub bytes_per_day: Option<f64>,
    /// When `kept_bytes` reaches `quota_bytes`; null without a quota.
    pub quota_forecast: Option<StorageForecast>,
    /// What needs attention; empty when nothing does.
    pub warnings: Vec<FootageWarning>,
}

/// Something about a camera's footage a person should act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum FootageWarning {
    /// `held_bytes` alone exceed `quota_bytes`. Nothing can bring the camera
    /// within its quota, and all its other footage is deleted trying: delete
    /// holds, or raise the quota.
    HeldExceedsQuota,
}

/// Where storage is heading at the last day's rate, under the retention
/// windows in force now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct StorageForecast {
    pub outcome: ForecastOutcome,
    /// Set when `outcome` is `fills`.
    pub fills_at: Option<Timestamp>,
}

/// Whether storage reaches its limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum ForecastOutcome {
    /// `bytes_per_day` is null, so there is nothing to forecast from.
    Unknown,
    /// Not within a year: old footage expires as fast as new is recorded.
    Stable,
    /// At `fills_at`.
    Fills,
    /// Already. The oldest footage no hold keeps is deleted to stay within
    /// it, except on a disk with `storage.disk_evict_enabled` off, which goes on filling.
    Full,
}

/// One administrative action, recorded when it committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AuditEntry {
    pub id: Uuid,
    pub occurred_at: Timestamp,
    /// `user:<sub>` of whoever acted.
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub resource_id: Option<String>,
    /// The footage it was of, for a copy that was made of some.
    pub footage: Option<AuditedFootage>,
}

/// A camera's footage over `[from, to)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct AuditedFootage {
    pub camera_id: Uuid,
    pub from: Timestamp,
    pub to: Timestamp,
}

/// Why footage was deleted: its mode does not keep it (`discarded`), its
/// days were over (`expired`), its camera was over its quota (`quota`), or
/// the store was filling up (`evicted`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum DeletionReason {
    Discarded,
    Expired,
    Quota,
    Evicted,
}

/// What was deleted of one hour of a camera's footage for one reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct FootageDeletion {
    pub reason: DeletionReason,
    /// Start of the earliest footage deleted.
    pub from: Timestamp,
    /// End of the latest. Some in between may have been kept.
    pub to: Timestamp,
    /// How many chunks, of about a minute each.
    pub chunks: u64,
    pub size_bytes: u64,
    /// When the last of it was deleted.
    pub deleted_at: Timestamp,
}

impl From<falcon_db::FootageDeletion> for FootageDeletion {
    fn from(d: falcon_db::FootageDeletion) -> Self {
        Self {
            reason: match d.reason {
                falcon_db::DeletionReason::Discarded => DeletionReason::Discarded,
                falcon_db::DeletionReason::Expired => DeletionReason::Expired,
                falcon_db::DeletionReason::Quota => DeletionReason::Quota,
                falcon_db::DeletionReason::Evicted => DeletionReason::Evicted,
            },
            from: d.started_at,
            to: d.ended_at,
            chunks: d.chunks,
            size_bytes: d.size_bytes,
            deleted_at: d.deleted_at,
        }
    }
}

impl From<falcon_db::AuditLogEntry> for AuditEntry {
    fn from(a: falcon_db::AuditLogEntry) -> Self {
        Self {
            id: a.id.as_uuid(),
            occurred_at: a.occurred_at,
            actor: a.actor,
            action: a.action,
            resource: a.resource,
            resource_id: a.resource_id,
            footage: a
                .details
                .and_then(|mut details| details.get_mut("footage").map(serde_json::Value::take))
                .and_then(|footage| serde_json::from_value(footage).ok()),
        }
    }
}

/// A device that answered a WS-Discovery probe, as it described itself.
/// Not enriched with identity or stream URIs: that needs ONVIF credentials
/// the API has no safe way to take (`falcon discover` resolves them
/// locally).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Schema)]
pub struct DiscoveredCamera {
    /// The device's stable endpoint reference, when it sent one.
    pub endpoint_reference: Option<String>,
    /// The socket address the reply came from.
    pub address: String,
    /// The ONVIF device-service URL: `onvif_url` in a camera config.
    pub device_url: Option<String>,
    /// The scopes the device advertised (location, hardware, name).
    pub scopes: Vec<String>,
}

impl From<DiscoveredDeviceInfo> for DiscoveredCamera {
    fn from(d: DiscoveredDeviceInfo) -> Self {
        Self {
            endpoint_reference: d.endpoint_reference,
            address: d.address,
            device_url: d.device_url,
            scopes: d.scopes,
        }
    }
}
