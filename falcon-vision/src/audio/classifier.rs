//! The classifier trait and its stub.

use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{AudioClass, CameraId};

use crate::error::CvError;

/// One classification produced by [`AudioClassifier::classify`]. Mirrors the
/// shape of [`crate::Detection`] (cv/audio.md "Types").
#[derive(Debug, Clone, PartialEq)]
pub struct SoundEvent {
    pub class: AudioClass,
    pub confidence: f32,
    /// Offset of the classified window's start within the analyzed buffer.
    pub offset: Duration,
}

/// Sound-event classifier over one mono 16 kHz f32 PCM analysis buffer.
/// Mirrors [`crate::ObjectDetector`] exactly in shape so the same
/// mock/stub/ORT layering applies (cv/audio.md "The `AudioClassifier`
/// trait").
#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait AudioClassifier: Send + Sync + 'static {
    /// Inference over one mono 16 kHz f32 PCM buffer (normalized to
    /// `[-1, 1]`) captured by `camera_id`. Results are already filtered by
    /// the implementation's own confidence threshold. The camera is the
    /// fairness key a batching implementation shares runs across; a
    /// stateless implementation ignores it.
    async fn classify(&self, camera_id: CameraId, pcm: &[f32]) -> Result<Vec<SoundEvent>, CvError>;

    /// Stable list of every class the implementation can emit.
    fn classes(&self) -> &[AudioClass];

    /// Stable metrics label (`falcon_cv_audio_classify_seconds{classifier=…}`).
    fn name(&self) -> &'static str;
}

/// Returns a canned event list ignoring the PCM (cv/audio.md
/// `StubAudioClassifier`): tests, plus the wiring fallback when
/// `audio.enabled = true` but no model file resolves — in that fallback the
/// server logs a loud startup warning that audio classification is inert.
#[derive(Debug, Clone, Default)]
pub struct StubAudioClassifier {
    pub events: Vec<SoundEvent>,
}

impl StubAudioClassifier {
    #[must_use]
    pub fn new(events: Vec<SoundEvent>) -> Self {
        Self { events }
    }
}

#[async_trait]
impl AudioClassifier for StubAudioClassifier {
    async fn classify(
        &self,
        _camera_id: CameraId,
        _pcm: &[f32],
    ) -> Result<Vec<SoundEvent>, CvError> {
        Ok(self.events.clone())
    }
    fn classes(&self) -> &[AudioClass] {
        &AudioClass::ALL
    }
    fn name(&self) -> &'static str {
        "stub"
    }
}
