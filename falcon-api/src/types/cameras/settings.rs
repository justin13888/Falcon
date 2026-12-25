//! What is set on a camera, and a partial change to it.

use kynos::prelude::*;
use serde::{Deserialize, Serialize};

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
pub(super) fn without_userinfo(raw: &str) -> String {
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
        use crate::types::settings::wide;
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
