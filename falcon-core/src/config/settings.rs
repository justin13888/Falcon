//! What the database holds (adr/0046): the global runtime settings and
//! each camera's settings. The bootstrap file ([`super::FalconConfig`])
//! holds only what the process needs before it can read either.

use serde::{Deserialize, Serialize};
use url::Url;
use validator::{Validate, ValidationError, ValidationErrors};

use super::{
    AudioConfig, CameraConfig, DescriptionConfig, DetectionConfig, FaceConfig, IngestConfig,
    MaskConfig, MotionSource, PlateConfig, RtspTransport, SearchConfig, ZoneConfig,
};
use crate::ids::CameraId;

/// The global runtime settings: one document in the `settings` table,
/// read and replaced whole through `GET`/`PUT /api/settings`. A change
/// rebuilds the runtime it feeds without a process restart (adr/0046).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct RuntimeSettings {
    #[validate(nested)]
    pub ingest: IngestConfig,
    #[validate(nested)]
    pub detection: DetectionConfig,
    #[validate(nested)]
    pub face: FaceConfig,
    #[validate(nested)]
    pub plates: PlateConfig,
    #[validate(nested)]
    pub search: SearchConfig,
    #[validate(nested)]
    pub descriptions: DescriptionConfig,
    #[validate(nested)]
    pub audio: AudioConfig,
}

impl RuntimeSettings {
    /// Every rule the settings must pass: the field ranges, then the ingest
    /// bounds the derive cannot express.
    ///
    /// # Errors
    ///
    /// The first broken rule, keyed by its section.
    pub fn check(&self) -> Result<(), ValidationErrors> {
        self.validate()?;
        // The timeouts bound failure detection, so zero would mean "every
        // attempt instantly times out" (a footgun, not a disable switch)
        // and a zero invalid-frame budget would tear down on the first
        // corrupt frame with no tolerance at all.
        if self.ingest.connect_timeout.is_zero()
            || self.ingest.read_timeout.is_zero()
            || self.ingest.max_consecutive_invalid_frames == 0
        {
            let mut wrapped = ValidationErrors::new();
            wrapped.add(
                "ingest",
                ValidationError::new("ingest_bounds").with_message(
                    "ingest.connect_timeout and ingest.read_timeout must be non-zero \
                     durations and ingest.max_consecutive_invalid_frames must be >= 1"
                        .into(),
                ),
            );
            return Err(wrapped);
        }
        Ok(())
    }
}

/// One camera's settings: everything about it but its identity (id, name,
/// URL, transport), its credentials, zones and masks. Stored as the
/// camera row's `settings_json`; a NULL column is [`Self::default`].
///
/// The defaults are what a camera added through the API runs with when it
/// names none (adr/0046): 2 s segments, footage kept forever, motion
/// gating off, detection and faces on, talk-back off, Falcon's own luma motion, LL-HLS
/// on (adr/0068) and no substream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct CameraSettings {
    /// The low-resolution substream analysed instead of the recorded URL
    /// (adr/0011). Same scheme rules as the camera's URL.
    pub substream_url: Option<Url>,
    /// ONVIF device-service endpoint; absent means Falcon never speaks
    /// ONVIF to the camera.
    pub onvif_url: Option<Url>,
    /// Subscribe to the camera's ONVIF pull-point events. Requires
    /// `onvif_url`.
    pub onvif_events: bool,
    /// What tells analysis where and when to look (adr/0035).
    pub motion_source: MotionSource,
    /// Seconds analysis continues after the device reports motion ended.
    #[validate(range(min = 0.0, max = 3600.0))]
    pub onvif_motion_hold_seconds: f64,
    /// Seconds after which a device alarm that never ended is over; `0`
    /// never expires one.
    #[validate(range(min = 0.0, max = 86400.0))]
    pub onvif_max_alarm_seconds: f64,
    /// Target segment duration in seconds.
    #[validate(range(min = 1.0, max = 60.0))]
    pub segment_duration_seconds: f32,
    /// Serve the live streams as Low-Latency HLS.
    pub llhls: bool,
    /// Target LL-HLS part length in seconds.
    #[validate(range(min = 0.1, max = 4.0))]
    pub part_duration_seconds: f32,
    /// Fraction of the analysis pixels that must change to fire the gate.
    #[validate(range(exclusive_min = 0.0, max = 1.0))]
    pub motion_sensitivity: f32,
    /// Per-pixel luma delta counted as change.
    #[validate(range(min = 1, max = 255))]
    pub motion_luma_threshold: u8,
    /// Media seconds without motion before the gate goes idle.
    #[validate(range(min = 0.0, max = 3600.0))]
    pub motion_cooldown_seconds: f64,
    /// Run object detection on this camera.
    pub detection_enabled: bool,
    /// Run face recognition on this camera.
    pub face_enabled: bool,
    /// Let people talk through the camera's speaker (adr/0082).
    pub talkback_enabled: bool,
}

impl Default for CameraSettings {
    fn default() -> Self {
        Self {
            substream_url: None,
            onvif_url: None,
            onvif_events: false,
            motion_source: MotionSource::Luma,
            onvif_motion_hold_seconds: super::default_onvif_motion_hold_seconds(),
            onvif_max_alarm_seconds: super::default_onvif_max_alarm_seconds(),
            segment_duration_seconds: super::default_segment_duration_seconds(),
            llhls: super::default_llhls(),
            part_duration_seconds: super::default_part_duration_seconds(),
            motion_sensitivity: super::default_motion_sensitivity(),
            motion_luma_threshold: super::default_motion_luma_threshold(),
            motion_cooldown_seconds: super::default_motion_cooldown_seconds(),
            detection_enabled: true,
            face_enabled: true,
            talkback_enabled: false,
        }
    }
}

/// A camera's identity: the columns it is listed, sorted and joined by.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraIdentity {
    pub id: CameraId,
    pub name: String,
    pub url: Url,
    pub transport: RtspTransport,
}

impl CameraConfig {
    /// Assemble the configuration a camera's chain runs with from what the
    /// database holds for it. Credentials are left empty; the caller adds
    /// them once unsealed.
    #[must_use]
    pub fn from_parts(
        identity: CameraIdentity,
        settings: CameraSettings,
        zones: Vec<ZoneConfig>,
        masks: Vec<MaskConfig>,
    ) -> Self {
        let CameraIdentity {
            id,
            name,
            url,
            transport,
        } = identity;
        let CameraSettings {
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
        } = settings;
        Self {
            id,
            name,
            url,
            substream_url,
            username: None,
            password_env: None,
            password: None,
            onvif_url,
            onvif_events,
            motion_source,
            onvif_motion_hold_seconds,
            onvif_max_alarm_seconds,
            transport,
            segment_duration_seconds,
            llhls,
            part_duration_seconds,
            // Stored apart, in `recording_json` (adr/0046); the
            // reconciler sets it.
            recording: crate::RecordingSettings::keep_forever(),
            motion_sensitivity,
            motion_luma_threshold,
            motion_cooldown_seconds,
            zones,
            masks,
            detection_enabled,
            face_enabled,
            talkback_enabled,
        }
    }

    /// Every range and cross-field rule a camera must pass to run: what the
    /// import, the API and the reconciler each check.
    ///
    /// # Errors
    ///
    /// The broken rules.
    pub fn check(&self) -> Result<(), ValidationErrors> {
        self.validate()
    }

    /// The camera's identity columns.
    #[must_use]
    pub fn identity(&self) -> CameraIdentity {
        CameraIdentity {
            id: self.id,
            name: self.name.clone(),
            url: self.url.clone(),
            transport: self.transport,
        }
    }

    /// The camera's settings document: the inverse of [`Self::from_parts`].
    #[must_use]
    pub fn settings(&self) -> CameraSettings {
        let Self {
            id: _,
            name: _,
            url: _,
            substream_url,
            username: _,
            password_env: _,
            password: _,
            onvif_url,
            onvif_events,
            motion_source,
            onvif_motion_hold_seconds,
            onvif_max_alarm_seconds,
            transport: _,
            segment_duration_seconds,
            llhls,
            part_duration_seconds,
            recording: _,
            motion_sensitivity,
            motion_luma_threshold,
            motion_cooldown_seconds,
            zones: _,
            masks: _,
            detection_enabled,
            face_enabled,
            talkback_enabled,
        } = self;
        CameraSettings {
            substream_url: substream_url.clone(),
            onvif_url: onvif_url.clone(),
            onvif_events: *onvif_events,
            motion_source: *motion_source,
            onvif_motion_hold_seconds: *onvif_motion_hold_seconds,
            onvif_max_alarm_seconds: *onvif_max_alarm_seconds,
            segment_duration_seconds: *segment_duration_seconds,
            llhls: *llhls,
            part_duration_seconds: *part_duration_seconds,
            motion_sensitivity: *motion_sensitivity,
            motion_luma_threshold: *motion_luma_threshold,
            motion_cooldown_seconds: *motion_cooldown_seconds,
            detection_enabled: *detection_enabled,
            face_enabled: *face_enabled,
            talkback_enabled: *talkback_enabled,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
