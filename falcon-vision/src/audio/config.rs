//! What the analyzer is fed, and its thresholds.

use std::time::Duration;

use bytes::Bytes;
use falcon_core::{AudioClass, CameraId};

use crate::pcm::G711Law;

/// The per-stream decode configuration one audio frame carries — enough to
/// build the camera's PCM chain lazily on first frame. Mirrors
/// `falcon_media::AudioParameters` without coupling the crates (the
/// composition root maps between them), like [`crate::SchedulerKeyframe`].
#[derive(Debug, Clone)]
pub enum AudioStreamSpec {
    /// AAC-LC: the AudioSpecificConfig verbatim from the SDP fmtp `config`.
    Aac { audio_specific_config: Bytes },
    /// G.711 (8 kHz mono, RFC 3551 payload types 0/8).
    G711 { law: G711Law },
}

/// One coded audio access unit bound for the analyzer.
#[derive(Debug, Clone)]
pub struct AnalyzerAudioFrame {
    pub camera_id: CameraId,
    /// One coded audio frame as ingest delivered it (raw AAC access unit or
    /// one packet of G.711 companded samples).
    pub payload: Bytes,
    pub spec: AudioStreamSpec,
}

/// Analyzer tuning, wired from the `[audio]` section
/// ([configuration](../../docs/configuration.md)).
#[derive(Debug, Clone)]
pub struct AudioAnalyzerConfig {
    /// Drop events below this mapped-class score (`audio.confidence_threshold`).
    pub confidence_threshold: f32,
    /// Per-(camera, class) debounce window (`audio.event_debounce`).
    pub event_debounce: Duration,
    /// Classes that may force the motion gate open (`audio.trigger_classes`);
    /// empty (or `trigger_recording = false` upstream, which wires no
    /// trigger) disables triggering.
    pub trigger_classes: Vec<AudioClass>,
    /// How long a trigger holds the gate open (`audio.trigger_cooldown`).
    pub trigger_cooldown: Duration,
    /// Consecutive audio-decode failures per camera before the shared
    /// `cv:camera:{id}` health component degrades under the analyzer's
    /// `audio-decode` cause; the first successful decode recovers it. Wired
    /// from the same `detection.decode_failure_threshold` knob as keyframe
    /// decode ([cv/audio](../../docs/cv/audio.md) "Health"); `0` disables
    /// the signal (failures still count in
    /// `falcon_cv_audio_decode_failures_total`).
    pub decode_failure_threshold: u32,
}

impl Default for AudioAnalyzerConfig {
    fn default() -> Self {
        Self {
            confidence_threshold: 0.60,
            event_debounce: Duration::from_secs(30),
            trigger_classes: vec![
                AudioClass::SharpSound,
                AudioClass::Alarm,
                AudioClass::GlassBreak,
            ],
            trigger_cooldown: Duration::from_secs(30),
            decode_failure_threshold: 10,
        }
    }
}
