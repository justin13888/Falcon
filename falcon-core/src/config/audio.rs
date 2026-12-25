//! Sound-event detection.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

use super::humantime_serde_compat;

/// `[audio]` — sound-event classification ([cv/audio](../../docs/cv/audio.md),
/// [configuration](../../docs/configuration.md)). The whole subsystem is
/// **off by default** (cv/audio.md D7): with `enabled = false` nothing is
/// demuxed, no model is loaded, and every other key in this section is inert.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
#[validate(schema(function = "validate_audio_config"))]
pub struct AudioConfig {
    /// Master switch for audio demux and classification.
    pub enabled: bool,
    /// Path to the YAMNet ONNX model.
    pub model_path: PathBuf,
    /// Optional SHA-256 of the ONNX model (lowercase hex). Verified at
    /// startup; a mismatch aborts (cv/models.md D2).
    pub model_sha256: Option<String>,
    /// Minimum mapped-class score to emit a sound event.
    #[validate(range(min = 0.0, max = 1.0))]
    pub confidence_threshold: f32,
    /// Most 0.96 s analysis windows, across cameras, run as one YAMNet
    /// batch. The default is one camera's 4.8 s buffer.
    #[validate(range(min = 1, max = 64))]
    pub max_batch: u32,
    /// Debounce per (camera, class) — longer than detection's because a
    /// siren is continuous for minutes (cv/audio.md D2).
    #[serde(with = "humantime_serde_compat")]
    pub event_debounce: Duration,
    /// Let a sound event force the motion gate open; inert while
    /// `enabled = false`.
    pub trigger_recording: bool,
    /// Classes that may trigger recording. Legal values are the four pinned
    /// class names (`sharp_sound`, `alarm`, `glass_break`, `speech`);
    /// anything else is a load error.
    pub trigger_classes: Vec<String>,
    /// How long a triggering event holds the motion gate open.
    #[serde(with = "humantime_serde_compat")]
    pub trigger_cooldown: Duration,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model_path: PathBuf::from("models/yamnet.onnx"),
            model_sha256: None,
            confidence_threshold: 0.60,
            max_batch: 9,
            event_debounce: Duration::from_secs(30),
            trigger_recording: true,
            // `speech` deliberately excluded: far too common to gate
            // recording on (cv/audio.md "Audio-triggered recording").
            trigger_classes: vec![
                "sharp_sound".to_string(),
                "alarm".to_string(),
                "glass_break".to_string(),
            ],
            trigger_cooldown: Duration::from_secs(30),
        }
    }
}

/// A misspelled trigger class must be a startup error, not a silently dead
/// trigger — a class that can never fire means a sound that never records
/// (the `deny_unknown_fields` spirit, configuration.md D2).
fn validate_audio_config(cfg: &AudioConfig) -> Result<(), ValidationError> {
    for class in &cfg.trigger_classes {
        if crate::event_bus::AudioClass::parse(class).is_none() {
            return Err(ValidationError::new("audio_trigger_class").with_message(
                format!(
                    "audio.trigger_classes entry `{class}` is not a pinned audio class \
                     (sharp_sound, alarm, glass_break, speech)"
                )
                .into(),
            ));
        }
    }
    Ok(())
}
