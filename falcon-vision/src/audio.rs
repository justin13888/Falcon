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

use async_trait::async_trait;
use bytes::Bytes;
// `AudioClass` is canonical in `falcon-core` (the bus payload carries it);
// re-exported here as part of the audio surface, like the scheduler's use of
// core IDs (cv/audio.md "Types").
pub use falcon_core::AudioClass;
use falcon_core::{
    AudioEvent, AudioEventRow, CameraId, Clock, DetectionSink, Event, EventBus, EventId,
    EventPayload, HealthRegistry, HealthSignal, RecordingCursors, RecordingId, SegmentId,
};
use futures::stream::FuturesUnordered;
use futures::{Stream, StreamExt as _};
use jiff::Timestamp;
use metrics::{counter, histogram};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, warn};

use crate::deferred::{DeferredWrite, DeferredWriteQueue};
use crate::error::CvError;
use crate::pcm::{
    ANALYSIS_SAMPLE_RATE, AacPcmDecoder, AnalysisAccumulator, G711Law, MonoResampler, PcmChunk,
    decode_g711,
};

mod batch;

pub use batch::{
    AudioBatchConfig, AudioBatchError, AudioBatchScheduler, BatchAudioScorer, ClassScores,
};

/// How often the deferred-write queue retries failed audio rows — the same
/// cadence as the CV scheduler's flush tick (cv/pipeline.md deferred writes).
const DEFERRED_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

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

/// Per-camera PCM chain state (decode → downmix → resample → accumulate,
/// cv/audio.md "Per-camera flow" step 1), built lazily from the first
/// frame's [`AudioStreamSpec`].
enum PcmDecoder {
    Aac(AacPcmDecoder),
    G711(G711Law),
}

struct CameraAudioState {
    decoder: PcmDecoder,
    resampler: MonoResampler,
    accumulator: AnalysisAccumulator,
}

/// Outcome of a camera's PCM chain construction: a failed construction
/// (unsupported AAC configuration) disables analysis for that camera with
/// one WARN — it never fails the camera and never touches recording
/// (cv/audio.md D3).
enum CameraSlot {
    /// Boxed: the PCM chain (decoder + resampler + accumulator) is large
    /// next to the unit `Disabled` variant, and the map holds one slot per
    /// camera for the process lifetime.
    Active(Box<CameraAudioState>),
    Disabled,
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

    /// Record a finished classification and emit its events. Failures are
    /// logged and counted, never propagated (cv/audio.md D3).
    #[instrument(skip(self, done), fields(camera_id = %done.camera_id))]
    async fn finish_classification(&self, done: Classified) {
        histogram!("falcon_cv_audio_classify_seconds",
            "classifier" => self.classifier.name())
        .record(done.elapsed.as_secs_f64());
        let outcome = match done.result {
            Ok(events) => self.emit_events(done.camera_id, done.samples, events).await,
            Err(e) => Err(e),
        };
        if let Err(e) = outcome {
            warn!(camera_id = %done.camera_id, error = %e,
                "audio buffer classification failed");
        }
    }

    /// Steps 3–7 of the per-camera flow (cv/audio.md): threshold, debounce,
    /// persist-then-publish, then the optional gate trigger.
    async fn emit_events(
        &self,
        camera_id: CameraId,
        buffer_samples: usize,
        events: Vec<SoundEvent>,
    ) -> Result<(), CvError> {
        for event in events {
            if event.confidence < self.config.confidence_threshold {
                continue;
            }
            let key = (camera_id, event.class);
            let now = Instant::now();
            let should_emit = {
                let guard = self.last_emit.lock();
                !matches!(
                    guard.get(&key).copied(),
                    Some(last) if now.duration_since(last) < self.config.event_debounce
                )
            };
            if !should_emit {
                continue;
            }
            // `occurred_at` is the classified window's start (cv/audio.md
            // "Persistence and events"): the buffer ends ~now, so the window
            // start is `now - (buffer span - offset)`.
            let buffer_span =
                Duration::from_secs_f64(buffer_samples as f64 / f64::from(ANALYSIS_SAMPLE_RATE));
            let occurred_at = self.clock.now()
                - jiff::SignedDuration::try_from(buffer_span.saturating_sub(event.offset))
                    .unwrap_or(jiff::SignedDuration::ZERO);
            // One read shared by the row and the envelope, so a segment cut
            // between them cannot make a subscriber and the database
            // disagree about the same event id's footage.
            let (recording_id, segment_id) = self.footage_for(camera_id);
            let row = AudioEventRow {
                id: EventId::new(),
                camera_id,
                recording_id,
                segment_id,
                occurred_at,
                label: event.class.as_str().to_string(),
                confidence: event.confidence,
                acknowledged_at: None,
            };
            // Persist BEFORE publish (steps 5-6; pipeline.md D2): the row is
            // the durable record, the bus is lossy fan-out. A failed insert
            // defers the row (the event still publishes — alert timeliness
            // beats row/event consistency); with no queue, nothing was
            // persisted or published, so the debounce is NOT armed.
            if let Err(e) = self.sink.insert_sound_event(&row).await {
                match &self.deferred {
                    Some(queue) => {
                        warn!(error = %e, row_id = %row.id,
                            "audio event insert failed; deferring row for retry");
                        queue.enqueue(DeferredWrite::Audio(row.clone()));
                    }
                    None => return Err(e.into()),
                }
            }
            self.last_emit.lock().insert(key, now);
            // Publish with the persisted row's identity (Event::with_identity)
            // so a subscriber's Event.id is the id `acknowledgeAudioEvent`
            // accepts (api/graphql.md "Event identity").
            self.event_bus.publish(Event::with_identity(
                row.id,
                row.occurred_at,
                EventPayload::AudioEvent(AudioEvent {
                    camera_id,
                    recording_id,
                    segment_id,
                    class: event.class,
                    confidence: event.confidence,
                }),
            ));
            counter!("falcon_cv_audio_events_total",
                "class" => event.class.as_str())
            .increment(1);
            // Step 7: the one-way, fire-and-forget gate trigger — after the
            // durable effects, and never able to fail them (cv/audio.md D3).
            if let Some(trigger) = &self.trigger
                && self.config.trigger_classes.contains(&event.class)
            {
                // Armed from the emitting instant on the analyzer's clock —
                // the wall clock that stamps frame `received_at` at ingest —
                // so a recorder deciding frames late still keys the window
                // on when those frames arrived.
                trigger.force_open(camera_id, self.clock.now(), self.config.trigger_cooldown);
                counter!("falcon_cv_audio_triggers_total",
                    "camera" => camera_id.to_string())
                .increment(1);
            }
        }
        Ok(())
    }
}

/// Most analysis buffers classifying at once across every camera. Each
/// camera completes a buffer every 4.8 s, so this only binds when the
/// classifier has fallen far behind.
const MAX_BUFFERS_IN_FLIGHT: usize = 64;

/// One analysis buffer's classification, ready to emit.
struct Classified {
    camera_id: CameraId,
    samples: usize,
    elapsed: Duration,
    result: Result<Vec<SoundEvent>, CvError>,
}

/// Classify one buffer. Owns everything it touches, so the analyzer can
/// hold many of these in flight at once.
async fn classify_buffer(
    classifier: Arc<dyn AudioClassifier>,
    camera_id: CameraId,
    buffer: Vec<f32>,
) -> Classified {
    let started = Instant::now();
    let result = classifier.classify(camera_id, &buffer).await;
    Classified {
        camera_id,
        samples: buffer.len(),
        elapsed: started.elapsed(),
        result,
    }
}

fn build_camera_state(spec: &AudioStreamSpec) -> Result<CameraAudioState, CvError> {
    let (decoder, input_rate) = match spec {
        AudioStreamSpec::Aac {
            audio_specific_config,
        } => {
            let dec = AacPcmDecoder::new(audio_specific_config)?;
            let rate = dec.sample_rate();
            (PcmDecoder::Aac(dec), rate)
        }
        AudioStreamSpec::G711 { law } => (PcmDecoder::G711(*law), 8_000),
    };
    Ok(CameraAudioState {
        decoder,
        resampler: MonoResampler::new(input_rate)?,
        accumulator: AnalysisAccumulator::new(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use falcon_core::{BroadcastEventBus, HealthSignal, WallClock};
    use falcon_db::{AudioFilter, AudioRepo, Repositories};
    use futures::stream;

    use super::*;

    fn sound(class: AudioClass, confidence: f32) -> SoundEvent {
        SoundEvent {
            class,
            confidence,
            offset: Duration::ZERO,
        }
    }

    /// A G.711 frame that fills one whole 4.8 s analysis buffer per push:
    /// 8 kHz µ-law input doubles to 16 kHz, so 38 400+ input samples cover
    /// the 76 800-sample buffer (plus resampler latency slack).
    fn g711_frame(camera_id: CameraId) -> AnalyzerAudioFrame {
        AnalyzerAudioFrame {
            camera_id,
            payload: Bytes::from(vec![0x80u8; 48_000]),
            spec: AudioStreamSpec::G711 { law: G711Law::Ulaw },
        }
    }

    struct RecordingTriggerSpy {
        calls: Mutex<Vec<(CameraId, Duration)>>,
        armed_at: Mutex<Vec<Timestamp>>,
    }

    impl RecordingTriggerSpy {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                armed_at: Mutex::new(Vec::new()),
            }
        }
    }

    impl RecordingTrigger for RecordingTriggerSpy {
        fn force_open(&self, camera_id: CameraId, at: Timestamp, cooldown: Duration) {
            self.calls.lock().push((camera_id, cooldown));
            self.armed_at.lock().push(at);
        }
    }

    async fn analyzer_with(
        classifier: Arc<dyn AudioClassifier>,
        config: AudioAnalyzerConfig,
    ) -> (AudioAnalyzer, Arc<dyn AudioRepo>, Arc<dyn EventBus>) {
        let pool = falcon_db::Pool::connect_in_memory_for_tests()
            .await
            .unwrap();
        let bundle = Arc::new(Repositories::from_pool(pool));
        let repo: Arc<dyn AudioRepo> = bundle.audio.clone();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let analyzer =
            AudioAnalyzer::new(config, classifier, bundle, bus.clone(), WallClock::shared());
        (analyzer, repo, bus)
    }

    /// S68 verify: classification produces debounced events, and the DB row
    /// lands before the bus event (identity contract — the bus envelope
    /// carries the persisted row's id).
    #[tokio::test]
    async fn events_persist_before_publish_and_share_identity() {
        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![
            sound(AudioClass::GlassBreak, 0.9),
            sound(AudioClass::Speech, 0.8),
        ]));
        let (analyzer, repo, bus) = analyzer_with(
            classifier,
            AudioAnalyzerConfig {
                event_debounce: Duration::ZERO,
                ..AudioAnalyzerConfig::default()
            },
        )
        .await;
        let mut sub = bus.subscribe();
        let camera_id = CameraId::new();
        let frames = stream::iter(vec![g711_frame(camera_id)]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();

        let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
        assert_eq!(rows.len(), 2, "one row per accepted classification");

        let mut published = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::AudioEvent(a) = &evt.payload {
                published.push((evt.id, evt.at, a.class));
            }
        }
        assert_eq!(published.len(), 2);
        // Row-before-bus identity: every published envelope id/at pair is a
        // persisted row's id/occurred_at.
        for (id, at, class) in published {
            let row = rows.iter().find(|r| r.id == id).expect("row for event id");
            assert_eq!(row.occurred_at, at);
            assert_eq!(row.label, class.as_str());
        }
    }

    /// cv/audio.md D2: per-(camera, class) debounce — a continuous alarm
    /// emits once per window, and a different class on the same camera is
    /// not suppressed by it.
    #[tokio::test]
    async fn debounce_is_per_camera_class() {
        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![
            sound(AudioClass::Alarm, 0.9),
            sound(AudioClass::Alarm, 0.85),
            sound(AudioClass::GlassBreak, 0.9),
        ]));
        let (analyzer, repo, _bus) = analyzer_with(
            classifier,
            AudioAnalyzerConfig {
                event_debounce: Duration::from_secs(60),
                ..AudioAnalyzerConfig::default()
            },
        )
        .await;
        let camera_id = CameraId::new();
        // Two full buffers: the second buffer's alarm + glass_break land
        // inside the debounce window.
        let frames = stream::iter(vec![g711_frame(camera_id), g711_frame(camera_id)]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();

        let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
        let alarms = rows.iter().filter(|r| r.label == "alarm").count();
        let glass = rows.iter().filter(|r| r.label == "glass_break").count();
        assert_eq!(alarms, 1, "the debounce collapses the alarm burst");
        assert_eq!(glass, 1, "a different class is not suppressed");
    }

    /// Step 3: events below `audio.confidence_threshold` never persist.
    #[tokio::test]
    async fn threshold_drops_low_confidence() {
        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
            AudioClass::Speech,
            0.2,
        )]));
        let (analyzer, repo, _bus) =
            analyzer_with(classifier, AudioAnalyzerConfig::default()).await;
        let frames = stream::iter(vec![g711_frame(CameraId::new())]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            repo.list(&AudioFilter::default(), 10, 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// S68 verify: a triggering class forces the gate open for
    /// `audio.trigger_cooldown`; `speech` (not in `trigger_classes`) never
    /// does.
    #[tokio::test]
    async fn trigger_fires_for_trigger_classes_only() {
        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![
            sound(AudioClass::GlassBreak, 0.95),
            sound(AudioClass::Speech, 0.95),
        ]));
        let spy = Arc::new(RecordingTriggerSpy::new());
        let cooldown = Duration::from_secs(30);
        let (analyzer, _repo, _bus) = analyzer_with(
            classifier,
            AudioAnalyzerConfig {
                event_debounce: Duration::ZERO,
                trigger_cooldown: cooldown,
                ..AudioAnalyzerConfig::default()
            },
        )
        .await;
        let analyzer = analyzer.with_trigger(spy.clone());
        let camera_id = CameraId::new();
        let frames = stream::iter(vec![g711_frame(camera_id)]);
        let before = Timestamp::now();
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();
        let after = Timestamp::now();

        let calls = spy.calls.lock();
        assert_eq!(
            *calls,
            vec![(camera_id, cooldown)],
            "glass_break triggers once; speech never triggers"
        );
        // The window is armed on the wall clock that stamps frame
        // `received_at`, at the instant the event was emitted.
        let armed_at = spy.armed_at.lock();
        assert!(
            armed_at.iter().all(|at| (before..=after).contains(at)),
            "armed at {armed_at:?}, outside the run [{before}, {after}]"
        );
    }

    /// cv/audio.md D3 + deferred-write posture: a failing insert defers the
    /// row, the event still publishes immediately, and the trigger still
    /// fires — a DB outage can never stop a recording trigger.
    #[tokio::test]
    async fn insert_failure_defers_but_still_publishes_and_triggers() {
        let mut repo = falcon_core::MockDetectionSink::new();
        repo.expect_insert_sound_event().returning(|_| {
            Err(falcon_core::PortError::from_boxed(
                "synthetic outage".into(),
            ))
        });
        let repo: Arc<dyn DetectionSink> = Arc::new(repo);
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let queue = Arc::new(DeferredWriteQueue::new(
            8,
            Duration::from_secs(300),
            WallClock::shared(),
            Arc::new(HealthSignal::new("cv:persistence", bus.clone())),
            "audio-writes",
        ));
        let spy = Arc::new(RecordingTriggerSpy::new());
        let analyzer = AudioAnalyzer::new(
            AudioAnalyzerConfig {
                event_debounce: Duration::ZERO,
                ..AudioAnalyzerConfig::default()
            },
            Arc::new(StubAudioClassifier::new(vec![sound(
                AudioClass::Alarm,
                0.9,
            )])),
            repo,
            bus,
            WallClock::shared(),
        )
        .with_deferred_queue(queue.clone())
        .with_trigger(spy.clone());

        let camera_id = CameraId::new();
        let frames = stream::iter(vec![g711_frame(camera_id)]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(queue.depth(), 1, "the failed row is deferred, not lost");
        let mut published = 0;
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if matches!(evt.payload, EventPayload::AudioEvent(_)) {
                published += 1;
            }
        }
        assert_eq!(published, 1, "the event publishes despite the DB outage");
        assert_eq!(spy.calls.lock().len(), 1, "the trigger fires regardless");
    }

    /// A camera whose audio configuration the decoder rejects gets analysis
    /// disabled with one WARN — later frames are ignored, nothing errors,
    /// and other cameras are unaffected (cv/audio.md "PCM extraction").
    #[tokio::test]
    async fn unsupported_audio_config_disables_only_that_camera() {
        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
            AudioClass::Alarm,
            0.9,
        )]));
        let (analyzer, repo, _bus) = analyzer_with(
            classifier,
            AudioAnalyzerConfig {
                event_debounce: Duration::ZERO,
                ..AudioAnalyzerConfig::default()
            },
        )
        .await;
        let bad_camera = CameraId::new();
        let good_camera = CameraId::new();
        let bad = AnalyzerAudioFrame {
            camera_id: bad_camera,
            payload: Bytes::from_static(b"junk"),
            spec: AudioStreamSpec::Aac {
                audio_specific_config: Bytes::from_static(&[0xff, 0xff, 0xff]),
            },
        };
        let frames = stream::iter(vec![bad.clone(), bad, g711_frame(good_camera)]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();

        let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].camera_id, good_camera);
    }

    /// cv/audio.md "Health": a camera streaming corrupt AAC degrades its
    /// shared `cv:camera:{id}` component exactly once at
    /// `decode_failure_threshold` consecutive failures — never an event per
    /// frame — and the first successful decode afterwards recovers it. A
    /// valid AudioSpecificConfig with junk access units exercises the
    /// per-frame decode failure (not the build-time chain disable).
    #[tokio::test]
    async fn corrupt_aac_degrades_camera_health_once_and_success_recovers() {
        use falcon_core::{HealthStatus, SystemHealthEvent};

        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::default());
        let pool = falcon_db::Pool::connect_in_memory_for_tests()
            .await
            .unwrap();
        let repo = Arc::new(Repositories::from_pool(pool));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let analyzer = AudioAnalyzer::new(
            AudioAnalyzerConfig {
                decode_failure_threshold: 3,
                ..AudioAnalyzerConfig::default()
            },
            classifier,
            repo,
            bus.clone(),
            WallClock::shared(),
        );

        let camera_id = CameraId::new();
        // AAC-LC, 44.1 kHz, stereo — a valid ASC, so the PCM chain builds
        // and each junk payload fails in `decode`, not at construction.
        let junk = AnalyzerAudioFrame {
            camera_id,
            payload: Bytes::from_static(&[0xde, 0xad]),
            spec: AudioStreamSpec::Aac {
                audio_specific_config: Bytes::from_static(&[0x12, 0x10]),
            },
        };
        let frames = stream::iter(vec![junk.clone(), junk.clone(), junk.clone(), junk]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();

        let mut statuses = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::SystemHealth(SystemHealthEvent {
                component, status, ..
            }) = evt.payload
            {
                assert_eq!(component, format!("cv:camera:{camera_id}"));
                statuses.push(status);
            }
        }
        assert_eq!(
            statuses,
            vec![HealthStatus::Degraded],
            "4 corrupt frames at threshold 3: exactly one Degraded, no storm"
        );

        // The first successful decode recovers the audio-decode cause.
        analyzer.note_audio_decode_success(camera_id);
        let mut recovered = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::SystemHealth(SystemHealthEvent { status, .. }) = evt.payload {
                recovered.push(status);
            }
        }
        assert_eq!(recovered, vec![HealthStatus::Up]);
    }

    /// `forget_camera` clears the per-camera PCM slot, debounce, and
    /// decode-failure entries, recovering any standing degradation — no
    /// stale analyzer state survives a runtime camera removal
    /// (cv/pipeline.md).
    #[tokio::test]
    async fn forget_camera_clears_audio_state_and_recovers_health() {
        use falcon_core::{HealthStatus, SystemHealthEvent};

        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
            AudioClass::Alarm,
            0.9,
        )]));
        let (analyzer, _repo, bus) = analyzer_with(
            classifier,
            AudioAnalyzerConfig {
                event_debounce: Duration::from_secs(600),
                decode_failure_threshold: 1,
                ..AudioAnalyzerConfig::default()
            },
        )
        .await;
        let mut sub = bus.subscribe();
        let camera_id = CameraId::new();
        // One good G.711 buffer (arms the debounce + camera slot), then a
        // camera-slot-poisoning corrupt AAC camera is simulated by a direct
        // failure note (G.711 cannot fail; the AAC failure path is covered
        // above).
        let frames = stream::iter(vec![g711_frame(camera_id)]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();
        analyzer.note_audio_decode_failure(camera_id); // threshold 1 → Degraded
        assert!(!analyzer.cameras.lock().is_empty());
        assert!(!analyzer.last_emit.lock().is_empty());
        assert!(!analyzer.decode_failures.lock().is_empty());

        analyzer.forget_camera(camera_id);
        assert!(analyzer.cameras.lock().is_empty());
        assert!(analyzer.last_emit.lock().is_empty());
        assert!(analyzer.decode_failures.lock().is_empty());

        let mut statuses = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::SystemHealth(SystemHealthEvent { status, .. }) = evt.payload {
                statuses.push(status);
            }
        }
        assert_eq!(
            statuses,
            vec![HealthStatus::Degraded, HealthStatus::Up],
            "removal recovers the standing audio-decode degradation"
        );
    }

    /// No full buffer, no classify call: a camera whose audio stalls
    /// mid-buffer produces no events (pcm.rs accumulate contract).
    #[tokio::test]
    async fn partial_buffer_never_classifies() {
        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
            AudioClass::Alarm,
            0.9,
        )]));
        let (analyzer, repo, _bus) =
            analyzer_with(classifier, AudioAnalyzerConfig::default()).await;
        let frames = stream::iter(vec![AnalyzerAudioFrame {
            camera_id: CameraId::new(),
            payload: Bytes::from(vec![0x80u8; 800]), // 0.1 s of G.711
            spec: AudioStreamSpec::G711 { law: G711Law::Ulaw },
        }]);
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();
        assert!(
            repo.list(&AudioFilter::default(), 10, 0)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Completes no classification until `cameras` of them are in flight
    /// at once.
    struct RendezvousClassifier {
        barrier: tokio::sync::Barrier,
    }

    #[async_trait]
    impl AudioClassifier for RendezvousClassifier {
        async fn classify(
            &self,
            _camera_id: CameraId,
            _pcm: &[f32],
        ) -> Result<Vec<SoundEvent>, CvError> {
            self.barrier.wait().await;
            Ok(vec![sound(AudioClass::Alarm, 0.9)])
        }
        fn classes(&self) -> &[AudioClass] {
            &AudioClass::ALL
        }
        fn name(&self) -> &'static str {
            "rendezvous"
        }
    }

    /// Buffers from different cameras classify concurrently, so a batching
    /// classifier sees them together. A serial analyzer deadlocks here: the
    /// first camera's classification waits for the second's.
    #[tokio::test]
    async fn cameras_classify_concurrently_and_every_buffer_emits() {
        let classifier: Arc<dyn AudioClassifier> = Arc::new(RendezvousClassifier {
            barrier: tokio::sync::Barrier::new(2),
        });
        let (analyzer, repo, _bus) =
            analyzer_with(classifier, AudioAnalyzerConfig::default()).await;
        let (a, b) = (CameraId::new(), CameraId::new());
        let frames = stream::iter(vec![g711_frame(a), g711_frame(b)]);
        tokio::time::timeout(
            Duration::from_secs(10),
            analyzer.run(frames, CancellationToken::new()),
        )
        .await
        .expect("both cameras' buffers must be in flight together")
        .unwrap();
        let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
        let mut cameras: Vec<CameraId> = rows.iter().map(|r| r.camera_id).collect();
        cameras.sort_unstable();
        let mut expected = vec![a, b];
        expected.sort_unstable();
        assert_eq!(cameras, expected, "each camera's buffer emits once");
    }

    /// Records the most classifications ever running at once; each one
    /// holds for a while so that, unbounded, every ready frame would be in
    /// flight together.
    #[derive(Default)]
    struct PeakClassifier {
        active: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl AudioClassifier for PeakClassifier {
        async fn classify(
            &self,
            _camera_id: CameraId,
            _pcm: &[f32],
        ) -> Result<Vec<SoundEvent>, CvError> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.active.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(now, SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.active.fetch_sub(1, SeqCst);
            Ok(vec![sound(AudioClass::Alarm, 0.9)])
        }
        fn classes(&self) -> &[AudioClass] {
            &AudioClass::ALL
        }
        fn name(&self) -> &'static str {
            "peak"
        }
    }

    /// Backpressure: once `max_in_flight` buffers are classifying, frame
    /// intake waits for one to finish instead of growing the in-flight set,
    /// and every buffer still emits.
    #[tokio::test]
    async fn intake_waits_once_the_in_flight_limit_is_reached() {
        let classifier = Arc::new(PeakClassifier::default());
        let (mut analyzer, repo, _bus) =
            analyzer_with(classifier.clone(), AudioAnalyzerConfig::default()).await;
        analyzer.max_in_flight = 2;
        let cameras: Vec<CameraId> = (0..6).map(|_| CameraId::new()).collect();
        let frames = stream::iter(cameras.iter().map(|c| g711_frame(*c)).collect::<Vec<_>>());
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            classifier.peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the limit is reached and never exceeded"
        );
        let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
        assert_eq!(rows.len(), cameras.len(), "no buffer is lost by waiting");
    }

    /// The analyzer drains classifications still in flight when the frame
    /// stream ends, so the last buffer's events are not lost.
    #[tokio::test]
    async fn stream_end_drains_in_flight_classifications() {
        let classifier: Arc<dyn AudioClassifier> = Arc::new(StubAudioClassifier::new(vec![sound(
            AudioClass::Alarm,
            0.9,
        )]));
        let (analyzer, repo, _bus) =
            analyzer_with(classifier, AudioAnalyzerConfig::default()).await;
        let cameras: Vec<CameraId> = (0..5).map(|_| CameraId::new()).collect();
        let frames = stream::iter(cameras.iter().map(|c| g711_frame(*c)).collect::<Vec<_>>());
        analyzer
            .run(frames, CancellationToken::new())
            .await
            .unwrap();
        let rows = repo.list(&AudioFilter::default(), 10, 0).await.unwrap();
        assert_eq!(rows.len(), cameras.len());
    }
}
