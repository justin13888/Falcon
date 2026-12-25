//! One camera's configuration, its defaults and its checks.

use serde::{Deserialize, Serialize};
use url::Url;
use validator::{Validate, ValidationError};

use super::zones::{MaskConfig, ZoneConfig, validate_camera_masks, validate_camera_zones};
use crate::ids::CameraId;
use crate::recording::{RecordingSettings, validate_recording_settings};

#[derive(Debug, Clone, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields)]
#[validate(schema(function = "validate_camera_config"))]
pub struct CameraConfig {
    pub id: CameraId,
    #[validate(length(min = 1))]
    pub name: String,
    /// Where to pull frames from. `rtsp://` selects the production RTSP
    /// ingest; `synthetic://` selects the built-in test-pattern generator
    /// (dev/test/bench), whose cadence is tunable via
    /// `?fps=<1..=240>&keyframe_every=<1..=3600>` query parameters. No other
    /// scheme exists.
    pub url: Url,
    /// The camera's low-resolution substream, analysed instead of the
    /// recorded `url` (adr/0011-cpu-only-analysis.pkl): motion and object
    /// detection decode it continuously, so it should be H.264 at about
    /// 640x360. Same scheme rules and credentials as `url`. Absent, analysis
    /// falls back to the main stream's keyframes only: one frame per GOP,
    /// each decoded at full resolution.
    #[serde(default)]
    pub substream_url: Option<Url>,
    /// Optional basic/digest credentials, sealed in the database
    /// (adr/0046).
    pub username: Option<String>,
    /// Import only: `falcon config import` reads the password from the env
    /// var named here and seals it, so it never sits in a file. A camera
    /// read from the database never carries one.
    pub password_env: Option<String>,
    /// The camera's password, unsealed from the database (adr/0046). Held
    /// in memory only: it is never serialized, and its `Debug` is redacted.
    #[serde(skip)]
    pub password: Option<CameraPassword>,
    /// Optional ONVIF device-service endpoint for this camera
    /// (conventionally `http://<host>/onvif/device_service`), consumed by
    /// the pull-point event subscription (`onvif_events`, [stream/onvif]).
    /// **ONVIF is opt-in per camera**: absent means Falcon never speaks
    /// ONVIF to it. ONVIF requests authenticate with the same `username`/`password_env`
    /// pair as RTSP (stream/onvif.md D3).
    #[serde(default)]
    pub onvif_url: Option<Url>,
    /// Subscribe to the camera's ONVIF pull-point event stream and feed its
    /// motion notifications into recording ([stream/recording] "ONVIF
    /// -triggered force-open"). Requires `onvif_url`: capability is declared,
    /// never guessed from the RTSP host ([stream/onvif] D7).
    ///
    /// When the recording settings use `motion` mode the device's motion
    /// reinforces Falcon's own visual gate and takes over if that analysis
    /// turns out to be impossible for the camera's codec; otherwise it
    /// becomes the gate outright.
    #[serde(default)]
    pub onvif_events: bool,
    /// What tells the analysis pipeline where and when to look
    /// (adr/0035): Falcon's own Y-plane motion (`luma`, the default), the
    /// camera's ONVIF motion events (`onvif`), or either (`both`). `onvif`
    /// and `both` require `onvif_events`.
    #[serde(default)]
    pub motion_source: MotionSource,
    /// Seconds analysis continues after the device reports motion ended, so
    /// a subject that pauses is not lost between two alarms. Used by
    /// `motion_source = "onvif"` and `"both"`.
    #[serde(default = "default_onvif_motion_hold_seconds")]
    #[validate(range(min = 0.0, max = 3600.0))]
    pub onvif_motion_hold_seconds: f64,
    /// Seconds after which a device alarm that never reported motion ended
    /// is treated as over (ZoneMinder's `max_alarm_duration`); `0` never
    /// expires one. Only a fresh motion-start edge re-arms an expired
    /// alarm. Used by `motion_source = "onvif"` and `"both"`.
    #[serde(default = "default_onvif_max_alarm_seconds")]
    #[validate(range(min = 0.0, max = 86400.0))]
    pub onvif_max_alarm_seconds: f64,
    /// Preferred RTP transport.
    #[serde(default)]
    pub transport: RtspTransport,
    /// Target segment duration in seconds. Real segment length is rounded to
    /// the nearest keyframe boundary. Absent: 2 (adr/0046's defaults, the
    /// same an API-added camera gets).
    #[serde(default = "default_segment_duration_seconds")]
    #[validate(range(min = 1.0, max = 60.0))]
    pub segment_duration_seconds: f32,
    /// Serve this camera's live streams as Low-Latency HLS
    /// ([stream/hls] "Live"). On by default: `mise run e2e:live` holds it to
    /// two seconds from camera to screen in a real browser (adr/0068). Off
    /// serves plain HLS, several seconds behind; what is recorded is the
    /// same either way.
    #[serde(default = "default_llhls")]
    pub llhls: bool,
    /// Target length of one LL-HLS partial segment, in seconds
    /// ([stream/hls] `EXT-X-PART`). The live-edge latency floor: a player
    /// can start playing a part as soon as it is muxed rather than waiting
    /// for the whole segment. Parts are held in memory and never written to
    /// storage, so lowering this costs CPU and RAM, never disk writes
    /// ([operations/host-setup] "Write budget").
    #[serde(default = "default_part_duration_seconds")]
    #[validate(range(min = 0.1, max = 4.0))]
    pub part_duration_seconds: f32,
    /// Recording mode, schedule and retention tiers (adr/0044). The recorder
    /// writes every frame; retention keeps what these settings say. A
    /// motion gate marking chunks runs whenever the mode, or any schedule
    /// window's mode, is `motion`.
    #[serde(default)]
    pub recording: RecordingSettings,
    /// Fraction of the analysis pixels that must change before the gate
    /// fires ([stream/recording] `LumaDeltaGate`). Per-zone overrides arrive
    /// with motion zones; today this is the whole-frame sensitivity.
    #[serde(default = "default_motion_sensitivity")]
    #[validate(range(exclusive_min = 0.0, max = 1.0))]
    pub motion_sensitivity: f32,
    /// Per-pixel absolute luma delta (of 0..255) counted as changed; below
    /// it is sensor noise ([stream/recording] `LumaDeltaGate`, and the
    /// analysis pipeline's motion regions, adr/0011).
    #[serde(default = "default_motion_luma_threshold")]
    #[validate(range(min = 1, max = 255))]
    pub motion_luma_threshold: u8,
    /// Media time that must pass with no confirmed motion before the gate
    /// returns to idle ([stream/recording] cooldown & hysteresis).
    #[serde(default = "default_motion_cooldown_seconds")]
    #[validate(range(min = 0.0, max = 3600.0))]
    pub motion_cooldown_seconds: f64,
    /// Named polygon motion zones ([stream/recording] "Per-camera polygon
    /// zones"). Empty (the default) = one implicit zone covering the whole
    /// frame at `motion_sensitivity`; zones are opt-in refinement.
    #[serde(default)]
    pub zones: Vec<ZoneConfig>,
    /// Named polygons analysis never sees (adr/0038): their pixels are
    /// blanked in every decoded analysis frame before motion detection and
    /// inference. Recorded footage is passthrough and is not masked.
    #[serde(default)]
    pub masks: Vec<MaskConfig>,
    /// Run object/face detection on this camera? On by default.
    #[serde(default = "default_true")]
    pub detection_enabled: bool,
    /// Run face recognition on this camera? On by default.
    #[serde(default = "default_true")]
    pub face_enabled: bool,
    /// Let people talk through the camera's speaker, over its ONVIF
    /// backchannel (adr/0082)? Off by default.
    #[serde(default)]
    pub talkback_enabled: bool,
}

/// A camera password held in memory: zeroized on drop, redacted in `Debug`
/// (adr/0046). It reaches RTSP and ONVIF requests and nothing else.
#[derive(Clone, PartialEq, Eq)]
pub struct CameraPassword(zeroize::Zeroizing<String>);

impl CameraPassword {
    #[must_use]
    pub fn new(password: impl Into<String>) -> Self {
        Self(zeroize::Zeroizing::new(password.into()))
    }

    /// The password itself, for the request that authenticates with it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for CameraPassword {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CameraPassword(<redacted>)")
    }
}

pub(super) fn default_llhls() -> bool {
    true
}

pub(super) fn default_part_duration_seconds() -> f32 {
    0.5
}

pub(super) fn default_motion_sensitivity() -> f32 {
    0.02
}

pub(super) fn default_motion_luma_threshold() -> u8 {
    12
}

pub(crate) const fn default_segment_duration_seconds() -> f32 {
    2.0
}

const fn default_true() -> bool {
    true
}

pub(super) fn default_motion_cooldown_seconds() -> f64 {
    10.0
}

pub(super) fn default_onvif_motion_hold_seconds() -> f64 {
    5.0
}

pub(super) fn default_onvif_max_alarm_seconds() -> f64 {
    300.0
}

/// Which motion signal drives a camera's analysis (adr/0035).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MotionSource {
    /// Falcon's Y-plane motion regions on every sampled frame.
    #[default]
    Luma,
    /// The camera's ONVIF motion events: the analysis stream is decoded only
    /// while the device reports motion, and inference covers the whole
    /// frame.
    Onvif,
    /// Either signal triggers inference; the stream is always decoded.
    Both,
}

impl MotionSource {
    /// Whether this source consumes the device's ONVIF motion events.
    #[must_use]
    pub fn uses_onvif(self) -> bool {
        matches!(self, Self::Onvif | Self::Both)
    }
}

pub(super) fn validate_camera_config(camera: &CameraConfig) -> Result<(), ValidationError> {
    if camera.username.is_some() && camera.password_env.is_none() && camera.password.is_none() {
        return Err(ValidationError::new(
            "camera.username requires camera.password_env",
        ));
    }
    if camera.part_duration_seconds > camera.segment_duration_seconds {
        return Err(ValidationError::new(
            "camera.part_duration_seconds must not exceed camera.segment_duration_seconds",
        ));
    }
    validate_camera_zones(&camera.zones)?;
    validate_camera_masks(&camera.masks)?;
    validate_recording_settings(&camera.recording)?;
    if camera.onvif_events && camera.onvif_url.is_none() {
        return Err(ValidationError::new(
            "camera.onvif_events requires camera.onvif_url",
        ));
    }
    if camera.motion_source.uses_onvif() && !camera.onvif_events {
        return Err(ValidationError::new(
            "camera.motion_source onvif or both requires camera.onvif_events",
        ));
    }
    if let Some(onvif_url) = &camera.onvif_url
        && !matches!(onvif_url.scheme(), "http" | "https")
    {
        return Err(ValidationError::new(
            "camera.onvif_url scheme must be http or https",
        ));
    }
    if let Some(substream) = &camera.substream_url {
        match substream.scheme() {
            "rtsp" => {}
            "synthetic" => validate_synthetic_url(substream)?,
            _ => {
                return Err(ValidationError::new(
                    "camera.substream_url scheme must be rtsp or synthetic",
                ));
            }
        }
    }
    match camera.url.scheme() {
        "rtsp" => Ok(()),
        "synthetic" => validate_synthetic_url(&camera.url),
        _ => Err(ValidationError::new(
            "camera.url scheme must be rtsp or synthetic",
        )),
    }
}

/// Load-time validation of a `synthetic://` camera URL's query parameters, in
/// the same spirit as `deny_unknown_fields`: only `fps` (1..=240) and
/// `keyframe_every` (1..=3600) exist, and a typo'd or out-of-range parameter
/// is a startup error, not a silently applied default. The composition root
/// re-parses the (now known-valid) parameters when building the ingest.
fn validate_synthetic_url(url: &Url) -> Result<(), ValidationError> {
    for (key, value) in url.query_pairs() {
        let valid = match key.as_ref() {
            "fps" => value.parse::<u32>().is_ok_and(|v| (1..=240).contains(&v)),
            "keyframe_every" => value.parse::<u32>().is_ok_and(|v| (1..=3600).contains(&v)),
            _ => {
                return Err(ValidationError::new(
                    "synthetic camera URL accepts only fps and keyframe_every parameters",
                ));
            }
        };
        if !valid {
            return Err(ValidationError::new(
                "synthetic camera URL parameter out of range (fps 1..=240, keyframe_every 1..=3600)",
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtspTransport {
    #[default]
    Tcp,
    Udp,
}
