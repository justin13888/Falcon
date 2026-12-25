//! Sound-event classification ([cv/audio](../../docs/cv/audio.md)): the
//! `AudioClassifier` trait, the stub fallback, and the `AudioAnalyzer` — the
//! supervised consumer that decodes camera audio to PCM (via [`crate::pcm`]),
//! runs one classifier over each full 4.8 s analysis buffer, and turns
//! accepted classifications into `audio_events` rows, bus events, and
//! (optionally) a one-way "open the motion gate" trigger.
//!
//! The analyzer is structurally separate from the recording path
//! (cv/audio.md D3): it consumes a *copy* of the audio frames off a tee, its
//! only output into recording is the fire-and-forget [`RecordingTrigger`],
//! and every failure here is logged and counted, never propagated to a
//! recorder.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

// `AudioClass` is canonical in `falcon-core` (the bus payload carries it);
// re-exported here as part of the audio surface, like the scheduler's use of
// core IDs (cv/audio.md "Types").
pub use falcon_core::AudioClass;
use falcon_core::{
    CameraId, Clock, DetectionSink, EventBus, HealthRegistry, HealthSignal, RecordingCursors,
    RecordingId, SegmentId,
};
use futures::stream::FuturesUnordered;
use futures::{Stream, StreamExt as _};
use jiff::Timestamp;
use metrics::counter;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, warn};

use crate::deferred::DeferredWriteQueue;
use crate::error::CvError;
use crate::pcm::{PcmChunk, decode_g711};

mod batch;
mod classifier;
mod classify;
mod config;
mod state;

pub use batch::{
    AudioBatchConfig, AudioBatchError, AudioBatchScheduler, BatchAudioScorer, ClassScores,
};
#[cfg(any(test, feature = "mocks"))]
pub use classifier::MockAudioClassifier;
pub use classifier::{AudioClassifier, SoundEvent, StubAudioClassifier};
use classify::{MAX_BUFFERS_IN_FLIGHT, classify_buffer};
pub use config::{AnalyzerAudioFrame, AudioAnalyzerConfig, AudioStreamSpec};
use state::{CameraSlot, PcmDecoder, build_camera_state};

/// How often the deferred-write queue retries failed audio rows — the same
/// cadence as the CV scheduler's flush tick (cv/pipeline.md deferred writes).
const DEFERRED_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// One-way, non-blocking, infallible signal into the recording path
/// (cv/audio.md "Audio-triggered recording"): a qualifying sound event
/// forces the camera's motion gate open for the configured cooldown. The
/// audio path can open the gate and can do nothing else — it cannot close
/// it, cannot block it, and cannot fail it. Defined here (and implemented by
/// the composition root over the motion-gate directory) so the analyzer names
/// no gate type, mirroring [`crate::DecodedKeyframeSink`].
pub trait RecordingTrigger: Send + Sync + 'static {
    /// Force the camera's gate open for `cooldown` from `at`, the instant
    /// the analyzer emitted the event, on the clock that stamps each frame's
    /// `received_at` at ingest. Must be cheap and must never block or fail.
    fn force_open(&self, camera_id: CameraId, at: Timestamp, cooldown: Duration);
}

/// The supervised audio classification consumer ([server/wiring] task
/// inventory): consumes audio frames off the per-camera tees, maintains each
/// camera's PCM chain, and runs the classifier once per full 4.8 s buffer.
pub struct AudioAnalyzer {
    config: AudioAnalyzerConfig,
    classifier: Arc<dyn AudioClassifier>,
    /// Where sound events are persisted (adr/0029-crate-topology.pkl
    /// `DetectionSink` port).
    sink: Arc<dyn DetectionSink>,
    event_bus: Arc<dyn EventBus>,
    clock: Arc<dyn Clock>,
    /// Per-(camera, class) debounce (cv/audio.md D2): monotonic `Instant`,
    /// the same key shape as the detection scheduler's `(CameraId, label)`.
    last_emit: Mutex<HashMap<(CameraId, AudioClass), Instant>>,
    cameras: Mutex<HashMap<CameraId, CameraSlot>>,
    /// The one-way gate-open signal; `None` when `audio.trigger_recording`
    /// is off.
    trigger: Option<Arc<dyn RecordingTrigger>>,
    /// Failed row inserts enqueue here for bounded retry (cv/audio.md
    /// "Persistence and events"); without a queue an insert failure is
    /// logged and the row lost — the event still publishes.
    deferred: Option<Arc<DeferredWriteQueue>>,
    /// Shared per-component `HealthSignal` construction point: the analyzer
    /// degrades the SAME `cv:camera:{id}` instance the detection scheduler
    /// uses (wiring hands both the one registry), under its own
    /// [`CAUSE_AUDIO_DECODE`] cause (core/event-bus.md `HealthSignal`).
    health: Arc<HealthRegistry>,
    /// Per-camera consecutive audio-decode failure count backing the
    /// `audio-decode` cause (cv/audio.md "Health").
    decode_failures: Mutex<HashMap<CameraId, u32>>,
    /// Read-only view of where each camera's recording is, so audio events
    /// name their footage ([core/recording-cursor]). `None` leaves them
    /// unlinked, which is legal and was the only prior behaviour.
    cursors: Option<RecordingCursors>,
    /// Most buffers classifying at once; [`MAX_BUFFERS_IN_FLIGHT`] outside
    /// tests, which lower it to reach the backpressure path cheaply.
    max_in_flight: usize,
}

/// Cause key for consecutive audio-decode failures on `cv:camera:{id}`.
const CAUSE_AUDIO_DECODE: &str = "audio-decode";

impl std::fmt::Debug for AudioAnalyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioAnalyzer")
            .field("classifier", &self.classifier.name())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl AudioAnalyzer {
    #[must_use]
    pub fn new(
        config: AudioAnalyzerConfig,
        classifier: Arc<dyn AudioClassifier>,
        sink: Arc<dyn DetectionSink>,
        event_bus: Arc<dyn EventBus>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            config,
            classifier,
            sink,
            health: HealthRegistry::new(event_bus.clone()),
            event_bus,
            clock,
            last_emit: Mutex::new(HashMap::new()),
            cameras: Mutex::new(HashMap::new()),
            trigger: None,
            deferred: None,
            decode_failures: Mutex::new(HashMap::new()),
            cursors: None,
            max_in_flight: MAX_BUFFERS_IN_FLIGHT,
        }
    }

    /// Install the recording trigger (`audio.trigger_recording = true`).
    #[must_use]
    pub fn with_trigger(mut self, trigger: Arc<dyn RecordingTrigger>) -> Self {
        self.trigger = Some(trigger);
        self
    }

    /// Share the wiring's `HealthRegistry` so this analyzer degrades the
    /// same `cv:camera:{id}` signal instances the detection scheduler uses
    /// (core/event-bus.md `HealthSignal` — one instance per component).
    #[must_use]
    pub fn with_health_registry(mut self, health: Arc<HealthRegistry>) -> Self {
        self.health = health;
        self
    }

    /// The shared `cv:camera:{id}` signal for `camera_id`.
    fn camera_health(&self, camera_id: CameraId) -> Arc<HealthSignal> {
        self.health.component(format!("cv:camera:{camera_id}"))
    }

    /// Drop every per-camera entry held for `camera_id` — the PCM chain
    /// slot, per-class debounce, and audio-decode failure count — recovering
    /// any degradation this analyzer holds on its `cv:camera:{id}`
    /// component. Called by the server's camera registry when the camera's
    /// chain is stopped or rebuilt (cv/pipeline.md), so a long-lived process
    /// never accumulates state for removed cameras.
    pub fn forget_camera(&self, camera_id: CameraId) {
        self.cameras.lock().remove(&camera_id);
        self.last_emit.lock().retain(|(id, _), _| *id != camera_id);
        if self.decode_failures.lock().remove(&camera_id).is_some() {
            self.camera_health(camera_id).recover_cause(
                CAUSE_AUDIO_DECODE,
                "camera removed; audio analysis state cleared",
            );
        }
    }

    /// Record a consecutive audio-decode failure for `camera_id`; at
    /// `decode_failure_threshold` the shared `cv:camera:{id}` component
    /// degrades under the `audio-decode` cause (edge-triggered — a stream
    /// of corrupt access units produces one event, never one per frame).
    fn note_audio_decode_failure(&self, camera_id: CameraId) {
        let threshold = self.config.decode_failure_threshold;
        if threshold == 0 {
            return;
        }
        let failures = {
            let mut guard = self.decode_failures.lock();
            let entry = guard.entry(camera_id).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if failures >= threshold {
            self.camera_health(camera_id).degrade_cause(
                CAUSE_AUDIO_DECODE,
                format!(
                    "{failures} consecutive audio access-unit decode failures — corrupt or \
                     mis-signalled AAC stream (detection.decode_failure_threshold = {threshold})"
                ),
            );
        }
    }

    /// Record a successful audio decode: reset the consecutive counter and
    /// clear the `audio-decode` cause (the component recovers only once no
    /// other cause holds it Degraded).
    fn note_audio_decode_success(&self, camera_id: CameraId) {
        let failures = self.decode_failures.lock().remove(&camera_id).unwrap_or(0);
        if failures > 0 {
            self.camera_health(camera_id).recover_cause(
                CAUSE_AUDIO_DECODE,
                format!("audio access unit decoded after {failures} failures"),
            );
        }
    }

    /// Install the deferred-write queue for failed row inserts.
    #[must_use]
    pub fn with_recording_cursors(mut self, cursors: RecordingCursors) -> Self {
        self.cursors = Some(cursors);
        self
    }

    /// The recording and segment to attribute this camera's audio events
    /// to, or `(None, None)` when it is not recording.
    fn footage_for(&self, camera_id: CameraId) -> (Option<RecordingId>, Option<SegmentId>) {
        self.cursors
            .as_ref()
            .and_then(|c| c.get(camera_id))
            .map_or((None, None), |p| (Some(p.recording_id), Some(p.segment_id)))
    }

    /// Install the bounded deferred-write queue for failed row inserts.
    #[must_use]
    pub fn with_deferred_queue(mut self, queue: Arc<DeferredWriteQueue>) -> Self {
        self.deferred = Some(queue);
        self
    }

    /// Drive the analyzer until `cancel` fires or the frame stream ends.
    #[instrument(skip_all)]
    pub async fn run<S>(&self, mut frames: S, cancel: CancellationToken) -> Result<(), CvError>
    where
        S: Stream<Item = AnalyzerAudioFrame> + Unpin + Send,
    {
        info!(
            classifier = self.classifier.name(),
            "audio analyzer started"
        );
        let mut flush_tick = tokio::time::interval(DEFERRED_FLUSH_INTERVAL);
        flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // Buffers being classified. Classification runs concurrently, so
        // buffers from different cameras reach a batching classifier
        // together; emission stays on this loop, one buffer at a time, so
        // debounce and persist-before-publish keep their serial semantics.
        let mut in_flight = FuturesUnordered::new();
        let mut frames_ended = false;
        loop {
            if frames_ended && in_flight.is_empty() {
                info!("audio frame stream ended");
                return Ok(());
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    debug!("audio analyzer cancellation requested");
                    return Ok(());
                }
                Some(done) = in_flight.next(), if !in_flight.is_empty() => {
                    self.finish_classification(done).await;
                }
                next = frames.next(), if !frames_ended => match next {
                    None => frames_ended = true,
                    Some(frame) => {
                        let buffers = match self.accumulate(&frame) {
                            Ok(buffers) => buffers,
                            Err(e) => {
                                warn!(camera_id = %frame.camera_id, error = %e,
                                    "audio frame handling failed");
                                continue;
                            }
                        };
                        for buffer in buffers {
                            // Backpressure: a classifier that falls behind
                            // stops frame intake here instead of growing
                            // the in-flight set without bound.
                            while in_flight.len() >= self.max_in_flight.max(1) {
                                if let Some(done) = in_flight.next().await {
                                    self.finish_classification(done).await;
                                }
                            }
                            in_flight.push(classify_buffer(
                                self.classifier.clone(),
                                frame.camera_id,
                                buffer,
                            ));
                        }
                    }
                },
                _ = flush_tick.tick(), if self.deferred.is_some() => {
                    if let Some(queue) = &self.deferred {
                        queue.flush(&self.sink).await;
                    }
                }
            }
        }
    }

    /// Decode one access unit through the camera's PCM chain; returns every
    /// full analysis buffer this frame completed (usually zero or one).
    fn accumulate(&self, frame: &AnalyzerAudioFrame) -> Result<Vec<Vec<f32>>, CvError> {
        let mut cameras = self.cameras.lock();
        let slot = match cameras.entry(frame.camera_id) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(match build_camera_state(&frame.spec) {
                    Ok(state) => CameraSlot::Active(Box::new(state)),
                    Err(err) => {
                        // One WARN, then silence: analysis is disabled for
                        // this camera; recording is unaffected (D3).
                        warn!(camera_id = %frame.camera_id, error = %err,
                            "unsupported audio configuration; audio analysis \
                             disabled for this camera");
                        CameraSlot::Disabled
                    }
                })
            }
        };
        let CameraSlot::Active(state) = slot else {
            return Ok(Vec::new());
        };
        let chunk: PcmChunk = match &mut state.decoder {
            PcmDecoder::Aac(dec) => match dec.decode(&frame.payload) {
                Ok(chunk) => {
                    self.note_audio_decode_success(frame.camera_id);
                    chunk
                }
                Err(e) => {
                    counter!("falcon_cv_audio_decode_failures_total",
                        "camera" => frame.camera_id.to_string())
                    .increment(1);
                    // Consecutive-failure health accounting (cv/audio.md
                    // "Health"): mirrors the keyframe decode-failure path so
                    // a camera streaming corrupt AAC degrades once instead
                    // of warning per frame forever.
                    self.note_audio_decode_failure(frame.camera_id);
                    return Err(e);
                }
            },
            // G.711 decode is total (a companded byte always maps to a
            // sample), so it neither fails nor participates in the counter.
            PcmDecoder::G711(law) => decode_g711(*law, &frame.payload),
        };
        let mono = crate::pcm::downmix_mono(&chunk.samples, chunk.channels);
        let resampled = state.resampler.push(&mono)?;
        Ok(state.accumulator.push(&resampled))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests;
