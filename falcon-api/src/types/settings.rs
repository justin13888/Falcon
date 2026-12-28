//! The global runtime settings (adr/0046), read and replaced whole.
//!
//! The wire shape mirrors `falcon_core::RuntimeSettings` field for field,
//! with durations as `*_seconds` numbers (millisecond precision) and paths
//! as strings. Every field is required on the way in: a client reads the
//! document, changes what it needs and writes all of it back with the
//! revision it read.

mod detection;
mod recognition;
mod search;

use std::path::PathBuf;
use std::time::Duration;

use falcon_core::{
    AudioConfig, DescriptionConfig, IngestConfig, PlateConfig, RuntimeSettings, SearchConfig,
};
use jiff::Timestamp;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

pub use detection::{DetectionSettings, ExecutionProvider};
pub use recognition::{FaceSettings, PlateSettings};
pub(super) use search::{DescriptionSettings, SearchSettings};

/// The runtime settings, with the revision a write must name.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct Settings {
    /// Bumped by every save; 0 until the first one, when the defaults
    /// apply.
    pub revision: i64,
    /// When the settings were last saved; absent at revision 0.
    pub updated_at: Option<Timestamp>,
    pub ingest: IngestSettings,
    pub detection: DetectionSettings,
    pub face: FaceSettings,
    pub plates: PlateSettings,
    pub search: SearchSettings,
    pub descriptions: DescriptionSettings,
    pub audio: AudioSettings,
}

/// A whole new settings document. It replaces the stored one only while
/// `revision` is still the stored revision; otherwise the write is a 409.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct UpdateSettings {
    /// The revision the document was read at.
    pub revision: i64,
    pub ingest: IngestSettings,
    pub detection: DetectionSettings,
    pub face: FaceSettings,
    pub plates: PlateSettings,
    pub search: SearchSettings,
    pub descriptions: DescriptionSettings,
    pub audio: AudioSettings,
}

/// RTSP ingest tuning, for every camera.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct IngestSettings {
    /// Budget for each RTSP setup phase. Positive.
    pub connect_timeout_seconds: f64,
    /// Time without video after which a session is torn down. Positive.
    pub read_timeout_seconds: f64,
    /// Malformed access units tolerated in a row. At least 1.
    pub max_consecutive_invalid_frames: u32,
}

/// Sound-event classification. Off by default.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct AudioSettings {
    pub enabled: bool,
    pub model_path: String,
    pub model_sha256: Option<String>,
    /// Minimum class score to report, 0 to 1.
    pub confidence_threshold: f64,
    /// Analysis windows per batch, 1 to 64.
    pub max_batch: u32,
    /// Debounce per camera and class.
    pub event_debounce_seconds: f64,
    /// Let a sound force recording on.
    pub trigger_recording: bool,
    /// Classes that may trigger recording: `sharp_sound`, `alarm`,
    /// `glass_break`, `speech`.
    pub trigger_classes: Vec<String>,
    /// How long a trigger holds recording on.
    pub trigger_cooldown_seconds: f64,
}

/// An `f32` as the `f64` it prints as, so `0.45` reads back as `0.45`
/// rather than `0.44999998807907104`.
pub(crate) fn wide(value: f32) -> f64 {
    value
        .to_string()
        .parse()
        .unwrap_or_else(|_| f64::from(value))
}

/// A wire number back to the `f32` the settings hold.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn narrow(value: f64) -> f32 {
    value as f32
}

fn seconds(value: Duration) -> f64 {
    value.as_secs_f64()
}

/// A wire duration, rounded to the millisecond the stored form keeps.
/// Negative, non-finite or absurd values are refused, naming `field`.
pub(crate) fn duration(field: &str, value: f64) -> Result<Duration, String> {
    if !value.is_finite() || value < 0.0 || value > 1.0e9 {
        return Err(format!(
            "{field} must be a finite number of seconds, 0 or more"
        ));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let millis = (value * 1000.0).round() as u64;
    Ok(Duration::from_millis(millis))
}

impl From<&IngestConfig> for IngestSettings {
    fn from(c: &IngestConfig) -> Self {
        Self {
            connect_timeout_seconds: seconds(c.connect_timeout),
            read_timeout_seconds: seconds(c.read_timeout),
            max_consecutive_invalid_frames: c.max_consecutive_invalid_frames,
        }
    }
}

impl IngestSettings {
    fn into_config(self) -> Result<IngestConfig, String> {
        Ok(IngestConfig {
            connect_timeout: duration(
                "ingest.connect_timeout_seconds",
                self.connect_timeout_seconds,
            )?,
            read_timeout: duration("ingest.read_timeout_seconds", self.read_timeout_seconds)?,
            max_consecutive_invalid_frames: self.max_consecutive_invalid_frames,
        })
    }
}

fn path(p: &std::path::Path) -> String {
    p.to_string_lossy().into_owned()
}

impl From<PlateSettings> for PlateConfig {
    fn from(s: PlateSettings) -> Self {
        Self {
            enabled: s.enabled,
            detector_model_path: PathBuf::from(s.detector_model_path),
            detector_model_sha256: s.detector_model_sha256,
            reader_model_path: PathBuf::from(s.reader_model_path),
            reader_model_sha256: s.reader_model_sha256,
            min_confidence: narrow(s.min_confidence),
            match_frames: s.match_frames,
        }
    }
}

impl From<SearchSettings> for SearchConfig {
    fn from(s: SearchSettings) -> Self {
        Self {
            enabled: s.enabled,
            image_model_path: PathBuf::from(s.image_model_path),
            image_model_sha256: s.image_model_sha256,
            text_model_path: PathBuf::from(s.text_model_path),
            text_model_sha256: s.text_model_sha256,
            vocabulary_path: PathBuf::from(s.vocabulary_path),
            vocabulary_sha256: s.vocabulary_sha256,
        }
    }
}

impl From<DescriptionSettings> for DescriptionConfig {
    fn from(s: DescriptionSettings) -> Self {
        Self {
            enabled: s.enabled,
            vision_model_path: PathBuf::from(s.vision_model_path),
            vision_model_sha256: s.vision_model_sha256,
            embeddings_model_path: PathBuf::from(s.embeddings_model_path),
            embeddings_model_sha256: s.embeddings_model_sha256,
            decoder_model_path: PathBuf::from(s.decoder_model_path),
            decoder_model_sha256: s.decoder_model_sha256,
            vocabulary_path: PathBuf::from(s.vocabulary_path),
            vocabulary_sha256: s.vocabulary_sha256,
        }
    }
}

impl From<&AudioConfig> for AudioSettings {
    fn from(c: &AudioConfig) -> Self {
        Self {
            enabled: c.enabled,
            model_path: path(&c.model_path),
            model_sha256: c.model_sha256.clone(),
            confidence_threshold: wide(c.confidence_threshold),
            max_batch: c.max_batch,
            event_debounce_seconds: seconds(c.event_debounce),
            trigger_recording: c.trigger_recording,
            trigger_classes: c.trigger_classes.clone(),
            trigger_cooldown_seconds: seconds(c.trigger_cooldown),
        }
    }
}

impl AudioSettings {
    fn into_config(self) -> Result<AudioConfig, String> {
        Ok(AudioConfig {
            enabled: self.enabled,
            model_path: PathBuf::from(self.model_path),
            model_sha256: self.model_sha256,
            confidence_threshold: narrow(self.confidence_threshold),
            max_batch: self.max_batch,
            event_debounce: duration("audio.event_debounce_seconds", self.event_debounce_seconds)?,
            trigger_recording: self.trigger_recording,
            trigger_classes: self.trigger_classes,
            trigger_cooldown: duration(
                "audio.trigger_cooldown_seconds",
                self.trigger_cooldown_seconds,
            )?,
        })
    }
}

impl Settings {
    /// Present stored settings.
    #[must_use]
    pub fn new(stored: &falcon_db::StoredSettings) -> Self {
        let s = &stored.settings;
        Self {
            revision: stored.revision,
            updated_at: stored.updated_at,
            ingest: (&s.ingest).into(),
            detection: (&s.detection).into(),
            face: (&s.face).into(),
            plates: (&s.plates).into(),
            search: (&s.search).into(),
            descriptions: (&s.descriptions).into(),
            audio: (&s.audio).into(),
        }
    }
}

impl UpdateSettings {
    /// The settings document this write carries. Field rules are checked
    /// by the caller with `RuntimeSettings::check`; this only refuses what
    /// cannot be represented, such as a negative duration.
    ///
    /// # Errors
    ///
    /// The first field that cannot be represented, named.
    pub fn into_settings(self) -> Result<RuntimeSettings, String> {
        Ok(RuntimeSettings {
            ingest: self.ingest.into_config()?,
            detection: self.detection.into_config()?,
            face: self.face.into_config()?,
            plates: self.plates.into(),
            search: self.search.into(),
            descriptions: self.descriptions.into(),
            audio: self.audio.into_config()?,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
