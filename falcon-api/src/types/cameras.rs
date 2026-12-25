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

/// One zone: a polygon in normalized `[0, 1]` frame coordinates, origin
/// top-left (stream/recording.md "Per-camera polygon zones"), with the
/// object filters that make a review item an alert (adr/0038).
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
/// whose pixels analysis never sees (adr/0038). Recorded footage is not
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

/// Where a camera's motion comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "snake_case")]
pub enum MotionSource {
    /// Falcon's own motion regions on every sampled frame.
    Luma,
    /// The camera's ONVIF motion events; needs `onvif_events`.
    Onvif,
    /// Either signal; needs `onvif_events`.
    Both,
}

impl From<falcon_core::MotionSource> for MotionSource {
    fn from(s: falcon_core::MotionSource) -> Self {
        match s {
            falcon_core::MotionSource::Luma => Self::Luma,
            falcon_core::MotionSource::Onvif => Self::Onvif,
            falcon_core::MotionSource::Both => Self::Both,
        }
    }
}

impl From<MotionSource> for falcon_core::MotionSource {
    fn from(s: MotionSource) -> Self {
        match s {
            MotionSource::Luma => Self::Luma,
            MotionSource::Onvif => Self::Onvif,
            MotionSource::Both => Self::Both,
        }
    }
}

/// How a camera records and is analysed (adr/0046).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Schema)]
pub struct CameraSettings {
    /// A lower-resolution stream analysis decodes instead of the main one.
    pub substream_url: Option<String>,
    /// The camera's ONVIF device service, `http` or `https`.
    pub onvif_url: Option<String>,
    /// Subscribe to the camera's ONVIF events; needs `onvif_url`.
    pub onvif_events: bool,
    pub motion_source: MotionSource,
    /// Seconds an ONVIF motion event holds motion on, 0 to 3600.
    pub onvif_motion_hold_seconds: f64,
    /// Longest an ONVIF alarm is believed, 0 to 86400.
    pub onvif_max_alarm_seconds: f64,
    /// Target segment length, 1 to 60 seconds.
    pub segment_duration_seconds: f64,
    /// Serve live view as low-latency HLS.
    pub llhls: bool,
    /// Low-latency part length, 0.1 to 4 seconds.
    pub part_duration_seconds: f64,
    /// Fraction of the frame that must change, above 0 and up to 1.
    pub motion_sensitivity: f64,
    /// Luma change a pixel needs to count, 1 to 255.
    pub motion_luma_threshold: u8,
    /// Seconds recording continues after motion stops, 0 to 3600.
    pub motion_cooldown_seconds: f64,
    /// Run object detection, when it is on globally.
    pub detection_enabled: bool,
    /// Run face recognition, when it is on globally.
    pub face_enabled: bool,
    /// Take audio for the camera's speaker, on a camera with an ONVIF
    /// backchannel.
    pub talkback_enabled: bool,
}

/// `raw` with any userinfo (`user:password@`) cut from its authority, so a
/// stored URL is never answered with credentials in it, even one that no
/// longer parses (issue 104). A URL without userinfo is answered as stored.
fn without_userinfo(raw: &str) -> String {
    if let Ok(mut url) = url::Url::parse(raw) {
        if url.username().is_empty() && url.password().is_none() {
            return raw.to_owned();
        }
        // A URL with userinfo has a host, so neither setter can fail.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        return url.into();
    }
    // Where a URL no longer parses, its authority cannot be told from its
    // path, so everything up to its last `@` is cut: an answer that loses
    // part of an unusable URL leaks nothing.
    let start = raw.find("://").map_or(0, |i| i + 3);
    let (scheme, rest) = raw.split_at(start);
    match rest.rfind('@') {
        Some(at) => format!("{scheme}{}", rest.get(at + 1..).unwrap_or_default()),
        None => raw.to_owned(),
    }
}

impl From<&falcon_core::CameraSettings> for CameraSettings {
    fn from(s: &falcon_core::CameraSettings) -> Self {
        use super::settings::wide;
        Self {
            substream_url: s
                .substream_url
                .as_ref()
                .map(|u| without_userinfo(u.as_str())),
            onvif_url: s.onvif_url.as_ref().map(|u| without_userinfo(u.as_str())),
            onvif_events: s.onvif_events,
            motion_source: s.motion_source.into(),
            onvif_motion_hold_seconds: s.onvif_motion_hold_seconds,
            onvif_max_alarm_seconds: s.onvif_max_alarm_seconds,
            segment_duration_seconds: wide(s.segment_duration_seconds),
            llhls: s.llhls,
            part_duration_seconds: wide(s.part_duration_seconds),
            motion_sensitivity: wide(s.motion_sensitivity),
            motion_luma_threshold: s.motion_luma_threshold,
            motion_cooldown_seconds: s.motion_cooldown_seconds,
            detection_enabled: s.detection_enabled,
            face_enabled: s.face_enabled,
            talkback_enabled: s.talkback_enabled,
        }
    }
}

/// Changes to a camera's settings; each absent field keeps its value, and
/// on a new camera its default. A URL field set to `""` clears it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Schema)]
pub struct CameraSettingsPatch {
    pub substream_url: Option<String>,
    pub onvif_url: Option<String>,
    pub onvif_events: Option<bool>,
    pub motion_source: Option<MotionSource>,
    pub onvif_motion_hold_seconds: Option<f64>,
    pub onvif_max_alarm_seconds: Option<f64>,
    pub segment_duration_seconds: Option<f64>,
    pub llhls: Option<bool>,
    pub part_duration_seconds: Option<f64>,
    pub motion_sensitivity: Option<f64>,
    pub motion_luma_threshold: Option<u8>,
    pub motion_cooldown_seconds: Option<f64>,
    pub detection_enabled: Option<bool>,
    pub face_enabled: Option<bool>,
    pub talkback_enabled: Option<bool>,
}

/// An optional URL setting: `""` clears it.
fn optional_url(field: &str, value: String) -> Result<Option<url::Url>, String> {
    if value.is_empty() {
        return Ok(None);
    }
    url::Url::parse(&value)
        .map(Some)
        .map_err(|e| format!("{field}: invalid url: {e}"))
}

impl CameraSettingsPatch {
    /// `settings` with this patch laid over them. Range and cross-field
    /// rules are the caller's to check on the assembled camera.
    ///
    /// # Errors
    ///
    /// A URL that does not parse, named.
    #[allow(clippy::cast_possible_truncation)]
    pub fn apply(
        self,
        mut s: falcon_core::CameraSettings,
    ) -> Result<falcon_core::CameraSettings, String> {
        let Self {
            substream_url,
            onvif_url,
            onvif_events,
            motion_source,
            onvif_motion_hold_seconds,
            onvif_max_alarm_seconds,
            segment_duration_seconds,
            llhls,
            part_duration_seconds,
            motion_sensitivity,
            motion_luma_threshold,
            motion_cooldown_seconds,
            detection_enabled,
            face_enabled,
            talkback_enabled,
        } = self;
        if let Some(v) = substream_url {
            s.substream_url = optional_url("settings.substream_url", v)?;
        }
        if let Some(v) = onvif_url {
            s.onvif_url = optional_url("settings.onvif_url", v)?;
        }
        if let Some(v) = onvif_events {
            s.onvif_events = v;
        }
        if let Some(v) = motion_source {
            s.motion_source = v.into();
        }
        if let Some(v) = onvif_motion_hold_seconds {
            s.onvif_motion_hold_seconds = v;
        }
        if let Some(v) = onvif_max_alarm_seconds {
            s.onvif_max_alarm_seconds = v;
        }
        if let Some(v) = segment_duration_seconds {
            s.segment_duration_seconds = v as f32;
        }
        if let Some(v) = llhls {
            s.llhls = v;
        }
        if let Some(v) = part_duration_seconds {
            s.part_duration_seconds = v as f32;
        }
        if let Some(v) = motion_sensitivity {
            s.motion_sensitivity = v as f32;
        }
        if let Some(v) = motion_luma_threshold {
            s.motion_luma_threshold = v;
        }
        if let Some(v) = motion_cooldown_seconds {
            s.motion_cooldown_seconds = v;
        }
        if let Some(v) = detection_enabled {
            s.detection_enabled = v;
        }
        if let Some(v) = face_enabled {
            s.face_enabled = v;
        }
        if let Some(v) = talkback_enabled {
            s.talkback_enabled = v;
        }
        Ok(s)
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
    /// Unique among cameras.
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
