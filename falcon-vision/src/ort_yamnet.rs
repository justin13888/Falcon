//! YAMNet ONNX sound-event classifier backed by `ort` — the production
//! [`AudioClassifier`] implementation (cv/audio.md `OrtYamnetClassifier`).
//!
//! Like the other ORT models it is not exercised by plain `cargo test`
//! (which would require a real ONNX artefact); the model-gated integration
//! test in `tests/ort_yamnet_inference.rs` drives it against a locally
//! provisioned model.
//!
//! Inputs:  `(1, 15360)` f32 raw waveform in `[-1, 1]` — one 0.96 s window
//!          at 16 kHz. The standard YAMNet ONNX export embeds its own
//!          log-mel front end, so no spectrogram is computed here.
//! Outputs: `(1, 521)` per-class scores over the AudioSet ontology, mapped
//!          down to Falcon's four pinned classes.

use std::sync::Arc;

use async_trait::async_trait;
use falcon_core::CameraId;
use ndarray::Array2;
use ort::session::Session;
use parking_lot::Mutex;
use tracing::instrument;

use crate::audio::{AudioClass, AudioClassifier, SoundEvent};
use crate::error::CvError;
use crate::model_store::ModelHandle;
use crate::pcm::{ANALYSIS_HOP_SAMPLES, ANALYSIS_SAMPLE_RATE, ANALYSIS_WINDOW_SAMPLES};

/// Number of AudioSet classes YAMNet scores.
pub const YAMNET_CLASS_COUNT: usize = 521;

/// The pinned 521 → 4 mapping (cv/audio.md "Mapping"): each Falcon class
/// owns a fixed set of AudioSet class indices, and the class score is the
/// **maximum** over its member indices — not the sum, because AudioSet
/// labels within a group are highly correlated and summing manufactures
/// confidence. Indices outside every group are discarded.
///
/// Indices and names come from `yamnet_class_map.csv` as shipped **inside
/// the TensorFlow Model Garden under Apache-2.0** — never from the
/// CC BY-SA 4.0 AudioSet ontology JSON (cv/audio.md "Model licensing and
/// provenance"). Pinned in the same spirit as [`crate::COCO_CLASSES`].
/// Verified against `yamnet_class_map.csv`
/// sha256 `cdf24d193e196d9e95912a2667051ae203e92a2ba09449218ccb40ef787c6df2`.
pub const YAMNET_CLASS_GROUPS: [(AudioClass, &[usize]); 4] = [
    // Gunshot/gunfire (421), Explosion (420), Bang (460), Slam (352),
    // Thump/thud (454), Breaking (464).
    (AudioClass::SharpSound, &[421, 420, 460, 352, 454, 464]),
    // Alarm (382), Siren (390), Civil defense siren (391),
    // Smoke detector/smoke alarm (393), Fire alarm (394), Car alarm (304).
    (AudioClass::Alarm, &[382, 390, 391, 393, 394, 304]),
    // Glass (435), Shatter (437).
    (AudioClass::GlassBreak, &[435, 437]),
    // Speech (0), Child speech (1), Conversation (2), Shout (6),
    // Screaming (11). The released YAMNet class map carries no separate
    // male/female speech classes — the parent Speech class covers them.
    (AudioClass::Speech, &[0, 1, 2, 6, 11]),
];

/// Map one window's 521 AudioSet scores down to the four pinned classes:
/// per class, the maximum over its member indices. Scores shorter than the
/// largest pinned index yield 0.0 for the missing members (defensive; the
/// output-shape check upstream already rejects non-521 outputs).
#[must_use]
pub fn map_yamnet_scores(scores: &[f32]) -> [(AudioClass, f32); 4] {
    YAMNET_CLASS_GROUPS.map(|(class, indices)| {
        let score = indices
            .iter()
            .filter_map(|&i| scores.get(i).copied())
            .fold(0.0f32, f32::max);
        (class, score)
    })
}

/// YAMNet inference parameters (cv/audio.md `YamnetConfig`). The framing
/// values default to the pinned pcm.rs constants and exist as fields so a
/// differently-framed export stays a config change, not a code fork.
#[derive(Debug, Clone)]
pub struct YamnetConfig {
    /// Input rate the model requires.
    pub sample_rate: u32,
    /// Samples per classified window (0.96 s).
    pub window_samples: usize,
    /// Hop between windows (0.48 s, 50 % overlap).
    pub hop_samples: usize,
    /// Minimum mapped-class score to emit a [`SoundEvent`].
    pub confidence_threshold: f32,
}

impl Default for YamnetConfig {
    fn default() -> Self {
        Self {
            sample_rate: ANALYSIS_SAMPLE_RATE,
            window_samples: ANALYSIS_WINDOW_SAMPLES,
            hop_samples: ANALYSIS_HOP_SAMPLES,
            confidence_threshold: 0.60,
        }
    }
}

pub struct OrtYamnetClassifier {
    session: Arc<Mutex<Session>>,
    config: YamnetConfig,
}

impl std::fmt::Debug for OrtYamnetClassifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtYamnetClassifier")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OrtYamnetClassifier {
    /// Load the model from the given handle. The caller is expected to have
    /// already run [`crate::ModelStore::ensure`] for integrity verification
    /// (the models.md contract, identical to `OrtYoloDetector::load`). Fails
    /// with `CvError` — never panics — on a bad model (cv/audio.md
    /// `StubAudioClassifier` contract).
    pub fn load(handle: &ModelHandle, config: YamnetConfig) -> Result<Self, CvError> {
        let session = Session::builder(crate::ort_runtime::ort_environment()?)?
            .commit_from_file(&handle.path)?;
        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            config,
        })
    }
}

#[async_trait]
impl AudioClassifier for OrtYamnetClassifier {
    #[instrument(skip(self, pcm), fields(samples = pcm.len()))]
    async fn classify(
        &self,
        _camera_id: CameraId,
        pcm: &[f32],
    ) -> Result<Vec<SoundEvent>, CvError> {
        let pcm = pcm.to_vec();
        let session = self.session.clone();
        let config = self.config.clone();
        // Inference is CPU-blocking; offload — one in-flight classification
        // per classifier, the detection.md D1 concurrency model. A panic in
        // the blocking task surfaces as CvError::Scheduler.
        tokio::task::spawn_blocking(move || {
            let mut guard = session.lock();
            run_windows(&mut guard, &pcm, &config)
        })
        .await
        .map_err(|e| CvError::Scheduler(format!("blocking task panicked: {e}")))?
    }

    fn classes(&self) -> &[AudioClass] {
        &AudioClass::ALL
    }

    fn name(&self) -> &'static str {
        "ort-yamnet"
    }
}

/// Score every full window in `pcm` (cv/audio.md "Audio framing": one
/// `SoundEvent` per (class, window) pair clearing the threshold; the
/// analyzer-side debounce collapses the bursts).
fn run_windows(
    session: &mut Session,
    pcm: &[f32],
    config: &YamnetConfig,
) -> Result<Vec<SoundEvent>, CvError> {
    let mut events = Vec::new();
    let mut start = 0usize;
    while start + config.window_samples <= pcm.len() {
        let window = pcm
            .get(start..start + config.window_samples)
            .ok_or_else(|| CvError::Scheduler("window bounds arithmetic broke".into()))?;
        let scores = run_one_window(session, window)?;
        let offset =
            std::time::Duration::from_secs_f64(start as f64 / f64::from(config.sample_rate));
        for (class, score) in map_yamnet_scores(&scores) {
            if score >= config.confidence_threshold {
                events.push(SoundEvent {
                    class,
                    confidence: score,
                    offset,
                });
            }
        }
        start += config.hop_samples.max(1);
    }
    Ok(events)
}

/// One `(1, window)` waveform in, one 521-score vector out. Accepts any
/// output layout whose last dimension is 521 (exports differ in leading
/// batch/frame dims); multiple frame rows collapse by per-class max,
/// consistent with the group mapping. Anything else is
/// `CvError::Scheduler` (unexpected output shape).
fn run_one_window(session: &mut Session, window: &[f32]) -> Result<Vec<f32>, CvError> {
    use ort::value::TensorRef;
    let input = Array2::from_shape_vec((1, window.len()), window.to_vec())
        .map_err(|e| CvError::Scheduler(format!("input tensor shape: {e}")))?;
    let input_value = TensorRef::from_array_view(input.view())?;
    let outputs = session.run(ort::inputs![input_value])?;
    let (_name, first_output) = outputs
        .iter()
        .next()
        .ok_or_else(|| CvError::Scheduler("no outputs from yamnet".into()))?;
    let (shape, buf): (&ort::value::Shape, &[f32]) = first_output.try_extract_tensor::<f32>()?;
    let dims: &[i64] = shape;
    let last_dim_is_classes = dims.last().copied() == Some(YAMNET_CLASS_COUNT as i64);
    if !last_dim_is_classes || !buf.len().is_multiple_of(YAMNET_CLASS_COUNT) {
        return Err(CvError::Scheduler(format!(
            "unexpected yamnet output shape: {dims:?}"
        )));
    }
    let mut scores = vec![0.0f32; YAMNET_CLASS_COUNT];
    for row in buf.chunks_exact(YAMNET_CLASS_COUNT) {
        for (acc, &s) in scores.iter_mut().zip(row) {
            *acc = acc.max(s);
        }
    }
    Ok(scores)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn mapping_takes_the_max_over_member_indices_not_the_sum() {
        let mut scores = vec![0.0f32; YAMNET_CLASS_COUNT];
        scores[435] = 0.4; // Glass
        scores[437] = 0.7; // Shatter
        let mapped = map_yamnet_scores(&scores);
        let glass = mapped
            .iter()
            .find(|(c, _)| *c == AudioClass::GlassBreak)
            .unwrap();
        assert!(
            (glass.1 - 0.7).abs() < f32::EPSILON,
            "max, not sum: got {}",
            glass.1
        );
    }

    #[test]
    fn indices_outside_every_group_are_discarded() {
        let mut scores = vec![0.0f32; YAMNET_CLASS_COUNT];
        scores[13] = 0.99; // Laughter — no pinned group owns it
        for (_, score) in map_yamnet_scores(&scores) {
            assert_eq!(score, 0.0);
        }
    }

    #[test]
    fn every_pinned_class_maps_from_its_documented_anchors() {
        // One anchor index per class, from the Apache-2.0 class map:
        // Gunshot/gunfire 421, Siren 390, Shatter 437, Speech 0.
        for (idx, class) in [
            (421, AudioClass::SharpSound),
            (390, AudioClass::Alarm),
            (437, AudioClass::GlassBreak),
            (0, AudioClass::Speech),
        ] {
            let mut scores = vec![0.0f32; YAMNET_CLASS_COUNT];
            scores[idx] = 0.9;
            let mapped = map_yamnet_scores(&scores);
            let hit = mapped.iter().find(|(c, _)| *c == class).unwrap();
            assert!((hit.1 - 0.9).abs() < f32::EPSILON, "{class:?} misses {idx}");
        }
    }

    #[test]
    fn groups_are_disjoint_and_in_range() {
        let mut seen = std::collections::HashSet::new();
        for (_, indices) in YAMNET_CLASS_GROUPS {
            for &i in indices {
                assert!(i < YAMNET_CLASS_COUNT, "index {i} out of range");
                assert!(seen.insert(i), "index {i} appears in two groups");
            }
        }
    }

    #[test]
    fn short_scores_vector_is_handled_defensively() {
        // A truncated vector must not panic; missing members read as 0.
        let scores = vec![0.5f32; 10];
        let mapped = map_yamnet_scores(&scores);
        let speech = mapped
            .iter()
            .find(|(c, _)| *c == AudioClass::Speech)
            .unwrap();
        assert!((speech.1 - 0.5).abs() < f32::EPSILON);
    }

    #[test]
    fn default_config_matches_the_pinned_framing() {
        let cfg = YamnetConfig::default();
        assert_eq!(cfg.sample_rate, 16_000);
        assert_eq!(cfg.window_samples, 15_360);
        assert_eq!(cfg.hop_samples, 7_680);
        assert!((cfg.confidence_threshold - 0.60).abs() < f32::EPSILON);
    }
}
