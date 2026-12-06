//! Cameras, their zones and their live stream.

use falcon_core::{MaskConfig, ZoneConfig};
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Where a camera is in its connection lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum CameraState {
    Disabled,
    Connecting,
    Healthy,
    Degraded,
    Unhealthy,
}

impl From<falcon_core::CameraState> for CameraState {
    fn from(s: falcon_core::CameraState) -> Self {
        match s {
            falcon_core::CameraState::Connecting => Self::Connecting,
            falcon_core::CameraState::Healthy => Self::Healthy,
            falcon_core::CameraState::Degraded => Self::Degraded,
            falcon_core::CameraState::Unhealthy => Self::Unhealthy,
            falcon_core::CameraState::Disabled => Self::Disabled,
        }
    }
}

/// Where a camera's effective zones come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum ZoneSource {
    /// The config file's `cameras.<label>.zones`, possibly none: the boot
    /// default, and what clearing the override returns to.
    Config,
    /// An override set through the API, authoritative over the config file
    /// until cleared.
    Api,
}

/// One zone: a polygon in normalized `[0, 1]` frame coordinates, origin
/// top-left (stream/recording.md "Per-camera polygon zones"), with the
/// object filters that make a review item an alert (adr/0037).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraZone {
    pub name: String,
    /// `[x, y]` vertices, at least three, every coordinate in `[0, 1]`.
    pub polygon: Vec<[f64; 2]>,
    /// The fraction of the zone that must change to fire, in `(0, 1]`.
    /// Absent inherits the camera's `motion_sensitivity`.
    pub sensitivity: Option<f64>,
    /// Object labels the zone counts. Absent or empty counts every label.
    pub objects: Option<Vec<String>>,
    /// The smallest object the zone counts, as a fraction of the frame's
    /// area in `[0, 1)`. Absent is `0`: any size.
    pub min_area: Option<f64>,
    /// Seconds an object must stay in the zone before it counts, in
    /// `[0, 86400]`. Absent is `0`: on entry.
    pub loitering_seconds: Option<f64>,
}

impl From<&ZoneConfig> for CameraZone {
    fn from(z: &ZoneConfig) -> Self {
        Self {
            name: z.name.clone(),
            polygon: z.polygon.clone(),
            sensitivity: z.sensitivity.map(f64::from),
            objects: Some(z.objects.clone()),
            min_area: Some(f64::from(z.min_area)),
            loitering_seconds: Some(z.loitering_seconds),
        }
    }
}

impl From<CameraZone> for ZoneConfig {
    #[allow(clippy::cast_possible_truncation)]
    fn from(z: CameraZone) -> Self {
        Self {
            name: z.name,
            polygon: z.polygon,
            sensitivity: z.sensitivity.map(|s| s as f32),
            objects: z.objects.unwrap_or_default(),
            min_area: z.min_area.map_or(0.0, |a| a as f32),
            loitering_seconds: z.loitering_seconds.unwrap_or(0.0),
        }
    }
}

/// One analysis mask: a polygon in normalized `[0, 1]` frame coordinates
/// whose pixels analysis never sees (adr/0037). Recorded footage is not
/// masked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraMask {
    pub name: String,
    /// `[x, y]` vertices, at least three, every coordinate in `[0, 1]`.
    pub polygon: Vec<[f64; 2]>,
}

impl From<&MaskConfig> for CameraMask {
    fn from(m: &MaskConfig) -> Self {
        Self {
            name: m.name.clone(),
            polygon: m.polygon.clone(),
        }
    }
}

impl From<CameraMask> for MaskConfig {
    fn from(m: CameraMask) -> Self {
        Self {
            name: m.name,
            polygon: m.polygon,
        }
    }
}

/// A camera Falcon records.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct Camera {
    pub id: Uuid,
    pub name: String,
    pub url: String,
    pub transport: String,
    pub state: CameraState,
    pub state_detail: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// The effective motion zones: the API override when one is set, else
    /// the config file's, else none (the implicit whole-frame zone).
    pub zones: Vec<CameraZone>,
    pub zones_source: ZoneSource,
    /// The effective analysis masks, resolved like `zones`.
    pub masks: Vec<CameraMask>,
    pub masks_source: ZoneSource,
}

/// A camera's effective zones and masks, each with where it came from.
#[derive(Debug, Clone)]
pub struct CameraRegions {
    pub zones: Vec<CameraZone>,
    pub zones_source: ZoneSource,
    pub masks: Vec<CameraMask>,
    pub masks_source: ZoneSource,
}

impl Camera {
    /// Present a camera row with its effective zones and masks.
    #[must_use]
    pub fn new(row: falcon_db::Camera, regions: CameraRegions) -> Self {
        let CameraRegions {
            zones,
            zones_source,
            masks,
            masks_source,
        } = regions;
        Self {
            id: row.id.as_uuid(),
            name: row.name,
            url: row.url,
            transport: row.transport,
            state: row.state.into(),
            state_detail: row.state_detail,
            created_at: row.created_at,
            updated_at: row.updated_at,
            zones,
            zones_source,
            masks,
            masks_source,
        }
    }
}

/// A camera to add. It starts recording as soon as it is added.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct AddCamera {
    /// Unique among cameras.
    pub name: String,
    /// An `rtsp://` or `synthetic://` URL.
    pub url: String,
    /// RTSP transport, `tcp` when absent.
    pub transport: Option<String>,
}

/// The fields of a camera to change; absent fields keep their value.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Schema)]
pub struct UpdateCamera {
    pub name: Option<String>,
    /// An `rtsp://` or `synthetic://` URL.
    pub url: Option<String>,
}

/// A camera's complete new zone list. It replaces the current list; an empty
/// list is a legal override meaning "no zones" (the whole frame), distinct
/// from clearing the override.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct SetZones {
    pub zones: Vec<CameraZone>,
}

/// A camera's complete new mask list. It replaces the current list; an empty
/// list is a legal override meaning "no masks", distinct from clearing the
/// override.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct SetMasks {
    pub masks: Vec<CameraMask>,
}

/// Where a camera's live HLS stream is served.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct LiveStream {
    pub camera_id: Uuid,
    pub master_url: String,
    pub playlist_url: String,
}
