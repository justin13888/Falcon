//! YAMNet ONNX sound-event classifier backed by `ort` — the production
//! [`AudioClassifier`] implementation.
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
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use falcon_core::CameraId;
use ndarray::Array2;
use ort::session::Session;
use parking_lot::Mutex;
use tracing::{info, instrument, warn};

use crate::audio::{AudioClass, AudioClassifier, BatchAudioScorer, ClassScores, SoundEvent};
use crate::error::CvError;
use crate::model_store::ModelHandle;
use crate::ort_runtime::{SessionTuning, tuned_session};
use crate::pcm::{ANALYSIS_HOP_SAMPLES, ANALYSIS_SAMPLE_RATE, ANALYSIS_WINDOW_SAMPLES};

/// Number of AudioSet classes YAMNet scores.
pub const YAMNET_CLASS_COUNT: usize = 521;

/// The pinned 521 → 4 mapping: each Falcon class
/// owns a fixed set of AudioSet class indices, and the class score is the
/// **maximum** over its member indices — not the sum, because AudioSet
/// labels within a group are highly correlated and summing manufactures
/// confidence. Indices outside every group are discarded.
///
/// Indices and names come from `yamnet_class_map.csv` as shipped **inside the
/// TensorFlow Model Garden under Apache-2.0** — never from the CC BY-SA 4.0
/// AudioSet ontology JSON. Pinned in the same spirit as
/// [`crate::COCO_CLASSES`]. Verified against `yamnet_class_map.csv` sha256
/// `cdf24d193e196d9e95912a2667051ae203e92a2ba09449218ccb40ef787c6df2`.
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
pub fn map_yamnet_scores(scores: &[f32]) -> ClassScores {
    YAMNET_CLASS_GROUPS.map(|(class, indices)| {
        let score = indices
            .iter()
            .filter_map(|&i| scores.get(i).copied())
            .fold(0.0f32, f32::max);
        (class, score)
    })
}

/// YAMNet inference parameters. The framing values default to the pinned
/// pcm.rs constants and exist as fields so a differently-framed export stays a
/// config change, not a code fork.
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

impl YamnetConfig {
    /// The start sample of every full window in a buffer of `len` samples. A
    /// trailing partial window is skipped.
    pub fn window_starts(&self, len: usize) -> impl Iterator<Item = usize> + use<> {
        let (window, hop) = (self.window_samples, self.hop_samples.max(1));
        (0..)
            .map(move |i: usize| i.saturating_mul(hop))
            .take_while(move |start| start.saturating_add(window) <= len)
    }

    /// The events one window's mapped scores yield: one per class clearing
    /// the threshold, offset to the window's start. The analyzer-side
    /// debounce collapses the bursts.
    #[must_use]
    pub fn window_events(&self, start: usize, scores: &ClassScores) -> Vec<SoundEvent> {
        let offset =
            std::time::Duration::from_secs_f64(start as f64 / f64::from(self.sample_rate.max(1)));
        scores
            .iter()
            .filter(|(_, score)| *score >= self.confidence_threshold)
            .map(|&(class, confidence)| SoundEvent {
                class,
                confidence,
                offset,
            })
            .collect()
    }
}

pub struct OrtYamnetClassifier {
    session: Arc<Mutex<Session>>,
    config: YamnetConfig,
    /// The model takes several windows per run. Cleared, once, if a batched
    /// run fails, so a model that only looked batchable falls back to one
    /// window per run instead of failing every batch.
    dynamic_batch: AtomicBool,
}

impl std::fmt::Debug for OrtYamnetClassifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrtYamnetClassifier")
            .field("config", &self.config)
            .field("dynamic_batch", &self.dynamic_batch.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl OrtYamnetClassifier {
    /// Load the model from the given handle. The caller is expected to have
    /// already run [`crate::ModelStore::ensure`] for integrity verification
    /// (identical to `OrtYoloDetector::load`). The session runs on the
    /// execution provider and thread budget `tuning` names (adr/0012).
    ///
    /// # Errors
    ///
    /// [`CvError::ProviderUnavailable`] when `tuning` requires a provider the
    /// runtime lacks, and any ONNX Runtime error building the session.
    pub fn load(
        handle: &ModelHandle,
        config: YamnetConfig,
        tuning: &SessionTuning,
    ) -> Result<Self, CvError> {
        let (session, provider) = tuned_session(&handle.path, tuning)?;
        // Batchable when the input is `(batch, samples)` with a dynamic
        // batch dimension; an unknown shape is tried and falls back.
        let shape: Option<Vec<i64>> = session
            .inputs()
            .first()
            .and_then(|input| input.dtype().tensor_shape())
            .map(|shape| shape.to_vec());
        let dynamic_batch = input_is_batchable(shape.as_deref());
        info!(
            model = %handle.path.display(),
            dynamic_batch,
            provider = provider.as_str(),
            intra_threads = tuning.intra_threads,
            "YAMNet session ready"
        );
        Ok(Self {
            session: Arc::new(Mutex::new(session)),
            config,
            dynamic_batch: AtomicBool::new(dynamic_batch),
        })
    }

    /// Score `windows` under one session lock: one run over the whole batch
    /// when the model takes a batch, otherwise one run per window.
    fn score_windows(&self, windows: &[Vec<f32>]) -> Result<Vec<ClassScores>, CvError> {
        let mut session = self.session.lock();
        score_with_fallback(windows, &self.dynamic_batch, |samples, n| {
            run_session(&mut session, samples, n)
        })
    }
}

/// Whether a model whose first input has `shape` takes several windows per
/// run: a `(batch, samples)` input with a dynamic (negative) batch
/// dimension. An unknown shape (`None`) is tried, and
/// [`score_with_fallback`] retreats if the batched run fails.
fn input_is_batchable(shape: Option<&[i64]>) -> bool {
    shape.is_none_or(|s| s.len() == 2 && s.first().is_some_and(|d| *d < 0))
}

/// Score `windows` through `run`, which runs one `(n, samples / n)` input
/// and returns one 521-score vector per window. Several equal-length
/// windows go through one run while `dynamic_batch` holds; a batched run
/// that fails clears it, once, and the same windows are rescored one per
/// run, so a model that only looked batchable degrades instead of failing
/// every batch.
fn score_with_fallback(
    windows: &[Vec<f32>],
    dynamic_batch: &AtomicBool,
    mut run: impl FnMut(&[f32], usize) -> Result<Vec<Vec<f32>>, CvError>,
) -> Result<Vec<ClassScores>, CvError> {
    let same_length = windows.windows(2).all(|w| match w {
        [a, b] => a.len() == b.len(),
        _ => true,
    });
    if windows.len() > 1 && same_length && dynamic_batch.load(Ordering::Relaxed) {
        let flat = windows.concat();
        match run(&flat, windows.len()) {
            Ok(rows) => return Ok(rows.iter().map(|r| map_yamnet_scores(r)).collect()),
            Err(e) => {
                warn!(error = %e,
                    "batched YAMNet run failed; running one window per run from now on");
                dynamic_batch.store(false, Ordering::Relaxed);
            }
        }
    }
    windows
        .iter()
        .map(|window| {
            let rows = run(window, 1)?;
            let row = rows
                .first()
                .ok_or_else(|| CvError::Scheduler("no yamnet scores".into()))?;
            Ok(map_yamnet_scores(row))
        })
        .collect()
}

impl BatchAudioScorer for OrtYamnetClassifier {
    fn score_batch(&self, windows: &[Vec<f32>]) -> Result<Vec<ClassScores>, CvError> {
        self.score_windows(windows)
    }

    fn framing(&self) -> &YamnetConfig {
        &self.config
    }

    fn name(&self) -> &'static str {
        "ort-yamnet"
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
        // per classifier, as for detection. A panic in
        // the blocking task surfaces as CvError::Scheduler.
        // Each window runs on its own; `AudioBatchScheduler` is the path
        // that shares runs across windows and cameras.
        tokio::task::spawn_blocking(move || {
            let mut guard = session.lock();
            let mut events = Vec::new();
            for start in config.window_starts(pcm.len()) {
                let window = pcm
                    .get(start..start + config.window_samples)
                    .ok_or_else(|| CvError::Scheduler("window bounds arithmetic broke".into()))?;
                let rows = run_session(&mut guard, window, 1)?;
                let row = rows
                    .first()
                    .ok_or_else(|| CvError::Scheduler("no yamnet scores".into()))?;
                events.extend(config.window_events(start, &map_yamnet_scores(row)));
            }
            Ok(events)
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

/// One `(n, samples / n)` run over `n` equal-length windows laid end to
/// end in `samples`; returns one 521-score vector per window.
fn run_session(session: &mut Session, samples: &[f32], n: usize) -> Result<Vec<Vec<f32>>, CvError> {
    use ort::value::TensorRef;
    let n = n.max(1);
    let input = Array2::from_shape_vec((n, samples.len() / n), samples.to_vec())
        .map_err(|e| CvError::Scheduler(format!("input tensor shape: {e}")))?;
    let input_value = TensorRef::from_array_view(input.view())?;
    let outputs = session.run(ort::inputs![input_value])?;
    let (_name, first_output) = outputs
        .iter()
        .next()
        .ok_or_else(|| CvError::Scheduler("no outputs from yamnet".into()))?;
    let (shape, buf): (&ort::value::Shape, &[f32]) = first_output.try_extract_tensor::<f32>()?;
    split_scores(shape, buf, n)
}

/// Split a run's output into `n` per-window 521-score vectors. Accepts any
/// layout whose last dimension is 521 (exports differ in leading
/// batch/frame dims); a window's several frame rows collapse by per-class
/// max, consistent with the group mapping. A batched output (`n > 1`) must
/// lead with the batch dimension, so the rows split evenly and in order
/// between windows. Anything else is `CvError::Scheduler`.
fn split_scores(dims: &[i64], buf: &[f32], n: usize) -> Result<Vec<Vec<f32>>, CvError> {
    let n = n.max(1);
    let last_dim_is_classes = dims.last().copied() == Some(YAMNET_CLASS_COUNT as i64);
    let per_window = buf.len() / n;
    let batch_leads = n == 1 || dims.first().copied() == Some(n as i64);
    if !last_dim_is_classes
        || !batch_leads
        || per_window == 0
        || !buf.len().is_multiple_of(n)
        || !per_window.is_multiple_of(YAMNET_CLASS_COUNT)
    {
        return Err(CvError::Scheduler(format!(
            "unexpected yamnet output shape {dims:?} for {n} windows"
        )));
    }
    Ok(buf
        .chunks_exact(per_window)
        .map(|window| {
            let mut scores = vec![0.0f32; YAMNET_CLASS_COUNT];
            for row in window.as_chunks::<YAMNET_CLASS_COUNT>().0 {
                for (acc, &s) in scores.iter_mut().zip(row) {
                    *acc = acc.max(s);
                }
            }
            scores
        })
        .collect())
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
    fn a_full_buffer_frames_into_nine_overlapping_windows() {
        let cfg = YamnetConfig::default();
        let starts: Vec<usize> = cfg
            .window_starts(crate::pcm::ANALYSIS_BUFFER_SAMPLES)
            .collect();
        assert_eq!(starts.len(), 9);
        assert_eq!(starts.first(), Some(&0));
        assert!(starts.windows(2).all(|w| w[1] - w[0] == cfg.hop_samples));
        let last = *starts.last().unwrap();
        assert!(last + cfg.window_samples <= crate::pcm::ANALYSIS_BUFFER_SAMPLES);
        assert_eq!(cfg.window_starts(cfg.window_samples - 1).count(), 0);
    }

    #[test]
    fn window_events_keep_classes_clearing_the_threshold_at_the_window_offset() {
        let cfg = YamnetConfig::default();
        let scores = [
            (AudioClass::SharpSound, 0.2),
            (AudioClass::Alarm, 0.6),
            (AudioClass::GlassBreak, 0.9),
            (AudioClass::Speech, 0.59),
        ];
        let events = cfg.window_events(cfg.hop_samples, &scores);
        let classes: Vec<AudioClass> = events.iter().map(|e| e.class).collect();
        assert_eq!(classes, vec![AudioClass::Alarm, AudioClass::GlassBreak]);
        assert!(
            events
                .iter()
                .all(|e| e.offset == std::time::Duration::from_millis(480))
        );
    }

    /// Output rows for `windows` windows of `frames` frame rows each, every
    /// score set to its window index plus a per-row bump.
    fn batched_output(windows: usize, frames: usize) -> Vec<f32> {
        (0..windows)
            .flat_map(|w| {
                (0..frames).flat_map(move |f| {
                    std::iter::repeat_n(w as f32 + f as f32 * 0.1, YAMNET_CLASS_COUNT)
                })
            })
            .collect()
    }

    #[test]
    fn a_batched_output_splits_per_window_in_order() {
        let n = 3;
        let classes = YAMNET_CLASS_COUNT as i64;
        let buf = batched_output(n, 2);
        let rows = split_scores(&[n as i64, 2, classes], &buf, n).unwrap();
        assert_eq!(rows.len(), n);
        for (w, row) in rows.iter().enumerate() {
            assert_eq!(row.len(), YAMNET_CLASS_COUNT);
            // Per-class max over the window's frames: the second row.
            assert!(row.iter().all(|&s| (s - (w as f32 + 0.1)).abs() < 1e-6));
        }
        let flat = split_scores(&[n as i64, classes], &batched_output(n, 1), n).unwrap();
        assert_eq!(flat.len(), n);
    }

    #[test]
    fn a_batched_output_must_lead_with_the_batch() {
        let classes = YAMNET_CLASS_COUNT as i64;
        // Six frame rows for three windows, but no leading batch dimension:
        // the rows cannot be attributed to windows safely.
        let buf = batched_output(3, 2);
        assert!(split_scores(&[6, classes], &buf, 3).is_err());
        assert!(split_scores(&[3, 2, 520], &buf, 3).is_err());
        assert!(split_scores(&[3, 0, classes], &[], 3).is_err());
    }

    #[test]
    fn a_single_window_output_accepts_any_leading_dims() {
        let classes = YAMNET_CLASS_COUNT as i64;
        let buf = batched_output(1, 3);
        let rows = split_scores(&[3, classes], &buf, 1).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].iter().all(|&s| (s - 0.2).abs() < 1e-6));
    }

    #[test]
    fn only_a_dynamic_two_dimensional_input_is_batchable() {
        assert!(input_is_batchable(Some(&[-1, 15_360])));
        assert!(input_is_batchable(None), "an unknown shape is tried");
        assert!(
            !input_is_batchable(Some(&[1, 15_360])),
            "fixed batch of one"
        );
        assert!(!input_is_batchable(Some(&[15_360])), "waveform-only input");
        assert!(!input_is_batchable(Some(&[-1, 1, 15_360])));
        assert!(!input_is_batchable(Some(&[])));
    }

    /// A runner standing in for the session: it fails every batched run
    /// when `batch_fails`, and scores window `i` (its first sample) at
    /// index 0 (Speech) otherwise. Records each run's window count.
    fn fake_run(
        batch_fails: bool,
        calls: &mut Vec<usize>,
    ) -> impl FnMut(&[f32], usize) -> Result<Vec<Vec<f32>>, CvError> + '_ {
        move |samples, n| {
            calls.push(n);
            if n > 1 && batch_fails {
                return Err(CvError::Scheduler("batch rejected".into()));
            }
            Ok(samples
                .chunks_exact(samples.len() / n)
                .map(|w| {
                    let mut row = vec![0.0f32; YAMNET_CLASS_COUNT];
                    row[0] = w[0];
                    row
                })
                .collect())
        }
    }

    fn speech(scores: &ClassScores) -> f32 {
        scores
            .iter()
            .find(|(c, _)| *c == AudioClass::Speech)
            .unwrap()
            .1
    }

    #[test]
    fn a_batchable_model_scores_all_windows_in_one_run() {
        let windows = vec![vec![0.1f32; 4], vec![0.2; 4], vec![0.3; 4]];
        let flag = AtomicBool::new(true);
        let mut calls = Vec::new();
        let scores = score_with_fallback(&windows, &flag, fake_run(false, &mut calls)).unwrap();
        assert_eq!(calls, vec![3]);
        assert!(flag.load(Ordering::Relaxed));
        let got: Vec<f32> = scores.iter().map(speech).collect();
        assert_eq!(got, vec![0.1, 0.2, 0.3]);
    }

    #[test]
    fn a_failed_batched_run_clears_the_flag_and_rescores_per_window() {
        let windows = vec![vec![0.1f32; 4], vec![0.2; 4], vec![0.3; 4]];
        let flag = AtomicBool::new(true);
        let mut calls = Vec::new();
        let scores = score_with_fallback(&windows, &flag, fake_run(true, &mut calls)).unwrap();
        assert_eq!(calls, vec![3, 1, 1, 1], "one failed batch, then per window");
        assert!(!flag.load(Ordering::Relaxed), "the fallback is sticky");
        let got: Vec<f32> = scores.iter().map(speech).collect();
        assert_eq!(got, vec![0.1, 0.2, 0.3], "same results, same order");

        // The next batch never tries the batched run again.
        let mut calls = Vec::new();
        score_with_fallback(&windows, &flag, fake_run(true, &mut calls)).unwrap();
        assert_eq!(calls, vec![1, 1, 1]);
    }

    #[test]
    fn unequal_windows_or_a_single_window_never_batch() {
        let flag = AtomicBool::new(true);
        let mut calls = Vec::new();
        let unequal = vec![vec![0.1f32; 4], vec![0.2; 5]];
        score_with_fallback(&unequal, &flag, fake_run(false, &mut calls)).unwrap();
        let single = vec![vec![0.1f32; 4]];
        score_with_fallback(&single, &flag, fake_run(false, &mut calls)).unwrap();
        assert_eq!(calls, vec![1, 1, 1]);
        assert!(flag.load(Ordering::Relaxed), "no batch failed");
    }

    #[test]
    fn a_per_window_failure_after_the_fallback_is_an_error() {
        let windows = vec![vec![0.1f32; 4], vec![0.2; 4]];
        let flag = AtomicBool::new(true);
        let result = score_with_fallback(&windows, &flag, |_, _| {
            Err(CvError::Scheduler("model broken".into()))
        });
        assert!(result.is_err());
        assert!(!flag.load(Ordering::Relaxed));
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
