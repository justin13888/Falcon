//! Cameras, their zones and their live stream.

mod geometry;
mod settings;

use falcon_core::{MaskConfig, ZoneConfig};
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use geometry::{CameraMask, CameraZone};
use settings::without_userinfo;
pub use settings::{CameraSettings, CameraSettingsPatch, MotionSource};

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

impl From<CameraMask> for MaskConfig {
    fn from(m: CameraMask) -> Self {
        Self {
            name: m.name,
            polygon: m.polygon,
        }
    }
}

/// A camera's username and password. Sealed under the master key when
/// written; never returned.
#[derive(Clone, Serialize, Deserialize, Schema)]
pub struct CameraCredentialsInput {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for CameraCredentialsInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraCredentialsInput")
            .field("username", &self.username)
            .finish_non_exhaustive()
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
    pub settings: CameraSettings,
    /// Whether credentials are stored; they are never returned.
    pub has_credentials: bool,
    /// The motion zones; none is the whole frame.
    pub zones: Vec<CameraZone>,
    /// The analysis masks.
    pub masks: Vec<CameraMask>,
}

impl Camera {
    /// Present a stored camera.
    #[must_use]
    pub fn new(record: falcon_db::CameraRecord) -> Self {
        let falcon_db::CameraRecord {
            camera: row,
            settings,
            zones,
            masks,
            credentials_sealed,
            config_revision: _,
        } = record;
        Self {
            id: row.id.as_uuid(),
            name: row.name,
            url: without_userinfo(&row.url),
            transport: row.transport,
            state: row.state.into(),
            state_detail: row.state_detail,
            created_at: row.created_at,
            updated_at: row.updated_at,
            settings: (&settings).into(),
            has_credentials: credentials_sealed.is_some(),
            zones: zones.iter().map(CameraZone::from).collect(),
            masks: masks.iter().map(CameraMask::from).collect(),
        }
    }
}

/// A camera to add. It starts recording as soon as it is added.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct AddCamera {
    /// Unique among cameras: one in use is a 409. Names are compared
    /// exactly, so case and spaces count.
    pub name: String,
    /// An `rtsp://` or `synthetic://` URL, without credentials in it.
    pub url: String,
    /// RTSP transport, `tcp` or `udp`; `tcp` when absent.
    pub transport: Option<String>,
    /// Absent fields take their defaults.
    pub settings: Option<CameraSettingsPatch>,
    pub credentials: Option<CameraCredentialsInput>,
}

/// The fields of a camera to change; absent fields keep their value.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Schema)]
pub struct UpdateCamera {
    /// Unique among cameras: another camera's name is a 409.
    pub name: Option<String>,
    /// An `rtsp://` or `synthetic://` URL, without credentials in it.
    pub url: Option<String>,
    /// `tcp` or `udp`.
    pub transport: Option<String>,
    pub settings: Option<CameraSettingsPatch>,
    /// Replace the stored credentials.
    pub credentials: Option<CameraCredentialsInput>,
    /// Remove the stored credentials; refused together with
    /// `credentials`.
    pub clear_credentials: Option<bool>,
}

/// A camera's complete new zone list. It replaces the current list; an
/// empty list is no zones, the whole frame.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct SetZones {
    pub zones: Vec<CameraZone>,
}

/// A camera's complete new mask list. It replaces the current list; an
/// empty list is no masks.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct SetMasks {
    pub masks: Vec<CameraMask>,
}

/// Which of a camera's streams to watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema, kynos::ParamValue)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    /// The low-resolution substream.
    Sub,
    /// The full-resolution stream, which is also the recorded one.
    Main,
}

/// Where a camera's live HLS stream is served.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct LiveStream {
    pub camera_id: Uuid,
    /// The stream the URLs below serve.
    pub stream: StreamKind,
    /// The multivariant playlist, with `token` in it. Players start here.
    pub master_url: String,
    /// The media playlist, with `token` in it.
    pub playlist_url: String,
    /// The stream token the URLs carry. Any `/streams/{camera_id}/...` URL
    /// takes a newer one in its place, so playback outlasts it.
    pub token: String,
    /// When `token` stops being accepted. Renew it before then.
    pub token_expires_at: Timestamp,
}

/// Admits to one camera's streams, live and recorded, for a few minutes as
/// the `token` query parameter of any `/streams/{camera_id}/...` URL.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct StreamToken {
    pub token: String,
    pub expires_at: Timestamp,
}
