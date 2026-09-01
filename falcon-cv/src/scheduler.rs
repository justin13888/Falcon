//! Detection scheduler.
//!
//! Subscribes to a `KeyframeNotice` stream coming from `falcon-stream`'s
//! `KeyframeBroadcaster`. For each keyframe:
//!
//! 0. Codec gate (cv/pipeline.md D7): if the active backend cannot decode
//!    the keyframe's codec at all, exclude the camera loudly — once — and
//!    skip; never a per-keyframe decode failure.
//! 1. Decode the NAL into pixels via a [`KeyframeDecoder`] — **every**
//!    keyframe, before any sampling ([stream/keyframes] "Two consumers").
//! 2. Hand the decoded image to the motion-gate sink unconditionally.
//! 3. Apply the sampling throttle (`detection.interval`) — it gates
//!    *inference only*, never decode and never the motion gate.
//! 4. Run object detection.
//! 5. For each detection, debounce per (camera, label) and (if novel)
//!    persist a `DetectionEventRow` and publish a `DetectionEvent` on the
//!    bus.
//! 6. If face recognition is enabled, run the face detector + embedder +
//!    matcher and emit `FaceMatchEvent`s for each successful match.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use falcon_core::{
    CameraId, Clock, DetectionEvent, Event, EventBus, EventId, EventPayload, FaceMatchEvent,
    HealthRegistry, HealthSignal, RecordingCursors, RecordingId, SegmentId,
};
use falcon_db::{DetectionEventRow, DetectionRepo, FaceMatchRow, FaceRepo};
use futures::{Stream, StreamExt as _};
use image::DynamicImage;
use metrics::{counter, histogram};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, warn};

use crate::decoder::{KeyframeCodec, KeyframeDecoder};
use crate::deferred::{DeferredWrite, DeferredWriteQueue};
use crate::detector::{Detection, ObjectDetector};
use crate::error::CvError;
use crate::face::{FaceDetector, FaceEmbedder, FaceMatcher};

/// How often the deferred-write queue retries failed rows
/// ([cv/pipeline](../../docs/cv/pipeline.md) deferred writes).
const DEFERRED_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// Configuration for the scheduler.
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    /// Per-camera minimum spacing between keyframes submitted to *inference*
    /// (`detection.interval`). Applies AFTER decode: every keyframe is
    /// decoded and handed to the motion-gate sink, and only then does the
    /// throttle decide whether the same image also runs inference — the gate
    /// must see every keyframe or it misses motion on short-GOP cameras;
    /// inference need not ([stream/keyframes] "Two consumers"). Bounds
    /// inference cost; `Duration::ZERO` disables the throttle. Independent of
    /// `event_debounce` (which gates event *emission* after inference).
    pub sample_interval: Duration,
    /// Skip detection runs that arrive within this window of the previous
    /// emission for the same (camera, label). Applies AFTER inference; the
    /// inference itself still runs every keyframe so latency stays low.
    pub event_debounce: Duration,
    /// Min confidence to emit a detection event.
    pub min_confidence: f32,
    /// Whether to run face recognition on the same keyframes.
    pub face_enabled: bool,
    /// Max face matches to emit per frame.
    pub max_faces_per_frame: usize,
    /// Consecutive keyframe-decode failures per camera before the
    /// `cv:camera:{id}` health component degrades
    /// (`detection.decode_failure_threshold`); first success recovers.
    /// `0` disables the signal (failures still count in metrics).
    pub decode_failure_threshold: u32,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            sample_interval: Duration::from_millis(500),
            event_debounce: Duration::from_secs(10),
            min_confidence: 0.45,
            face_enabled: true,
            max_faces_per_frame: 8,
            decode_failure_threshold: 10,
        }
    }
}

/// Lightweight keyframe descriptor accepted by [`DetectionScheduler::run`].
/// Mirrors `falcon_stream::KeyframeNotice` but avoids a dependency cycle.
#[derive(Debug, Clone)]
pub struct SchedulerKeyframe {
    pub camera_id: CameraId,
    /// The access unit's video codec, mirrored from the notice's
    /// `VideoCodec` (cv/pipeline.md D1). Consulted against
    /// `KeyframeDecoder::supports` BEFORE decode — the codec gate (D7): a
    /// camera whose codec the active backend cannot decode is excluded
    /// from analysis loudly, once, instead of failing every keyframe.
    pub codec: KeyframeCodec,
    pub payload: bytes::Bytes,
    /// The keyframe's presentation timestamp (media time). Forwarded to the
    /// motion-gate sink, whose verdict rendezvous and cooldown run on PTS
    /// ([stream/recording] `LumaDeltaGate`). Not consulted by inference.
    pub pts: Duration,
}

/// Consumer of every decoded keyframe, upstream of the sampling throttle.
///
/// The production implementation adapts the per-camera `LumaDeltaGate`
/// ([stream/recording] D8): the gate never decodes its own keyframes, it
/// rides the one decode this scheduler already performs. Defined here (and
/// mirrored, like [`SchedulerKeyframe`]) so `falcon-cv` keeps zero
/// dependency on `falcon-stream`; the composition root bridges the two.
pub trait DecodedKeyframeSink: Send + Sync + 'static {
    /// Called for **every successfully decoded** keyframe, before the
    /// sampling throttle. Runs on the scheduler task: implementations must
    /// stay cheap (the luma gate's analysis is sub-millisecond at the fixed
    /// 320x180 analysis resolution).
    fn keyframe_decoded(&self, camera_id: CameraId, pts: Duration, image: &DynamicImage);
}

pub struct DetectionScheduler {
    config: SchedulerConfig,
    decoder: Arc<dyn KeyframeDecoder>,
    detector: Arc<dyn ObjectDetector>,
    face_detector: Option<Arc<dyn FaceDetector>>,
    face_embedder: Option<Arc<dyn FaceEmbedder>>,
    face_matcher: Option<Arc<dyn FaceMatcher>>,
    detections_repo: Arc<dyn DetectionRepo>,
    faces_repo: Arc<dyn FaceRepo>,
    event_bus: Arc<dyn EventBus>,
    clock: Arc<dyn Clock>,
    last_emit: Mutex<HashMap<(CameraId, String), Instant>>,
    /// Wall-clock time (from the injected `Clock`) of the last keyframe that
    /// passed the sampling throttle, per camera. Drives the post-decode,
    /// pre-inference `sample_interval` throttle. Uses the `Clock` — not a
    /// raw `Instant` — so the throttle is deterministically testable.
    last_processed: Mutex<HashMap<CameraId, DateTime<Utc>>>,
    /// One shared `HealthSignal` per `cv:camera:{id}` component: the
    /// decode-failure path and the codec gate below (and the audio
    /// analyzer, via the same wiring-supplied registry) all degrade the SAME
    /// instance under distinct causes (core/event-bus.md `HealthSignal`), so
    /// one path's recovery never masks another's standing degradation.
    health: Arc<HealthRegistry>,
    /// Per-camera consecutive decode-failure count backing the
    /// [`CAUSE_VIDEO_DECODE`] cause of `cv:camera:{id}`
    /// (core/event-bus.md): a camera whose every keyframe fails to decode
    /// (wrong model of corruption, stream damage) degrades at
    /// `decode_failure_threshold`; the first successful decode recovers it.
    decode_health: Mutex<HashMap<CameraId, u32>>,
    /// Cameras excluded from analysis by the codec gate (cv/pipeline.md
    /// "Codec capability", D7): the active backend cannot decode their
    /// codec at all (H.265 on the CPU backend). Exclusion degrades the
    /// camera's shared signal exactly once under [`CAUSE_CODEC`]; the entry
    /// recovers (and is removed) only if the camera later delivers a
    /// supported codec — the backend itself never changes in-process (A5).
    codec_exclusions: Mutex<HashSet<CameraId>>,
    /// Read-only view of where each camera's recording currently is, used to
    /// stamp `recording_id`/`segment_id` on the events written here. `None`
    /// -- or a camera that is not recording -- leaves an event unlinked,
    /// which is legal everywhere and was the only behaviour before.
    cursors: Option<RecordingCursors>,
    /// When present, detection/face rows whose insert fails are queued here
    /// for bounded best-effort retry instead of being lost
    /// (cv/pipeline.md deferred writes). Without a queue, insert failures
    /// propagate as before (logged + counted, row lost).
    deferred: Option<Arc<DeferredWriteQueue>>,
    /// When present, every successfully decoded keyframe is handed here
    /// BEFORE the sampling throttle ([stream/keyframes] "Two consumers") —
    /// the motion gate's feed.
    motion_sink: Option<Arc<dyn DecodedKeyframeSink>>,
}

/// Cause key for consecutive keyframe-decode failures on `cv:camera:{id}`.
const CAUSE_VIDEO_DECODE: &str = "video-decode";
/// Cause key for the codec-gate exclusion on `cv:camera:{id}`.
const CAUSE_CODEC: &str = "codec";

impl std::fmt::Debug for DetectionScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetectionScheduler")
            .field("detector", &self.detector.name())
            .field("decoder", &self.decoder.name())
            .field("face_enabled", &self.config.face_enabled)
            .finish_non_exhaustive()
    }
}

impl DetectionScheduler {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: SchedulerConfig,
        decoder: Arc<dyn KeyframeDecoder>,
        detector: Arc<dyn ObjectDetector>,
        face_detector: Option<Arc<dyn FaceDetector>>,
        face_embedder: Option<Arc<dyn FaceEmbedder>>,
        face_matcher: Option<Arc<dyn FaceMatcher>>,
        detections_repo: Arc<dyn DetectionRepo>,
        faces_repo: Arc<dyn FaceRepo>,
        event_bus: Arc<dyn EventBus>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            config,
            decoder,
            detector,
            face_detector,
            face_embedder,
            face_matcher,
            detections_repo,
            faces_repo,
            health: HealthRegistry::new(event_bus.clone()),
            event_bus,
            clock,
            last_emit: Mutex::new(HashMap::new()),
            last_processed: Mutex::new(HashMap::new()),
            decode_health: Mutex::new(HashMap::new()),
            codec_exclusions: Mutex::new(HashSet::new()),
            deferred: None,
            motion_sink: None,
            cursors: None,
        }
    }

    /// Share the wiring's `HealthRegistry` so every writer of a
    /// `cv:camera:{id}` component — this scheduler and the audio analyzer —
    /// degrades the same signal instance (core/event-bus.md `HealthSignal`).
    /// Without this, the scheduler keeps a private registry, which is
    /// correct on its own but desynchronized from other components' writers.
    #[must_use]
    pub fn with_health_registry(mut self, health: Arc<HealthRegistry>) -> Self {
        self.health = health;
        self
    }

    /// The shared `cv:camera:{id}` signal for `camera_id`.
    fn camera_health(&self, camera_id: CameraId) -> Arc<HealthSignal> {
        self.health.component(format!("cv:camera:{camera_id}"))
    }

    /// Drop every per-camera entry held for `camera_id` — sampling-throttle
    /// window, per-label debounce, decode-failure count, codec exclusion —
    /// recovering any degradation this scheduler holds on its
    /// `cv:camera:{id}` component. Called by the server's camera registry
    /// when the camera's chain is stopped or rebuilt (cv/pipeline.md), so a
    /// long-lived process never accumulates state for removed cameras.
    pub fn forget_camera(&self, camera_id: CameraId) {
        self.last_processed.lock().remove(&camera_id);
        self.last_emit.lock().retain(|(id, _), _| *id != camera_id);
        let had_decode_failures = self.decode_health.lock().remove(&camera_id).is_some();
        let was_excluded = self.codec_exclusions.lock().remove(&camera_id);
        if had_decode_failures || was_excluded {
            let signal = self.camera_health(camera_id);
            signal.recover_cause(CAUSE_VIDEO_DECODE, "camera removed; analysis state cleared");
            signal.recover_cause(CAUSE_CODEC, "camera removed; analysis state cleared");
        }
    }

    /// Install the deferred-write queue ([cv/pipeline] deferred writes).
    #[must_use]
    pub fn with_deferred_queue(mut self, queue: Arc<DeferredWriteQueue>) -> Self {
        self.deferred = Some(queue);
        self
    }

    /// Install the decoded-keyframe sink feeding the motion gates
    /// ([stream/recording] D8, [stream/keyframes] "Two consumers").
    #[must_use]
    pub fn with_motion_sink(mut self, sink: Arc<dyn DecodedKeyframeSink>) -> Self {
        self.motion_sink = Some(sink);
        self
    }

    /// Install the shared recording cursors so events name their footage
    /// ([core/recording-cursor], [cv/pipeline] "Event linkage").
    ///
    /// Read-only: nothing here can influence recording, so architecture.md
    /// D4's one-way edge between the two dataflows is preserved.
    #[must_use]
    pub fn with_recording_cursors(mut self, cursors: RecordingCursors) -> Self {
        self.cursors = Some(cursors);
        self
    }

    /// The recording and segment to attribute a camera's events to right
    /// now, or `(None, None)` when it is not recording or no cursors are
    /// wired. Read once per emitted event rather than per frame, and never
    /// on a path that can block the recorder.
    fn footage_for(&self, camera_id: CameraId) -> (Option<RecordingId>, Option<SegmentId>) {
        self.cursors
            .as_ref()
            .and_then(|c| c.get(camera_id))
            .map_or((None, None), |p| (Some(p.recording_id), Some(p.segment_id)))
    }

    /// Codec gate (cv/pipeline.md "Codec capability", D7): a keyframe whose
    /// codec the active backend cannot decode at all. NOT a decode failure —
    /// it never reaches the decoder, never counts toward
    /// `detection.decode_failure_threshold`, and never increments
    /// `falcon_cv_keyframe_errors_total`. The first such keyframe excludes
    /// the camera loudly: one `WARN` naming the camera, the codec, the
    /// backend, and the remedy, plus a single `cv:camera:{id}` degradation.
    /// Every subsequent keyframe is skipped silently and only counted
    /// (`falcon_cv_unsupported_codec_keyframes_total{camera, codec}`).
    fn note_unsupported_codec(&self, camera_id: CameraId, codec: KeyframeCodec) {
        counter!("falcon_cv_unsupported_codec_keyframes_total",
            "camera" => camera_id.to_string(),
            "codec" => codec.as_str())
        .increment(1);
        if !self.codec_exclusions.lock().insert(camera_id) {
            // Already excluded: silent skip — one WARN per camera, never a
            // per-keyframe storm.
            return;
        }
        let backend = self.decoder.name();
        warn!(
            camera_id = %camera_id,
            codec = codec.as_str(),
            backend,
            "camera excluded from CV analysis: the active decode backend cannot decode this \
             codec. The camera still records and streams (passthrough is codec-agnostic), but \
             it will produce no detections or face matches; a motion-gated camera's gate, \
             starved of analysis, fails open and records continuously rather than never \
             (stream/recording.md D11 fail-open latch). Remedy: an NVDEC-capable GPU — run \
             the CUDA image and set `decode.backend` (cv/pipeline.md D7); a backend change \
             requires a restart"
        );
        self.camera_health(camera_id).degrade_cause(
            CAUSE_CODEC,
            format!(
                "keyframe codec {codec} is unsupported by decode backend `{backend}`; camera \
                 excluded from CV analysis — an NVDEC-capable GPU is required for {codec} \
                 (decode.backend, cv/pipeline.md D7)"
            ),
        );
    }

    /// A supported-codec keyframe arrived for `camera_id`: if the camera was
    /// excluded by the codec gate (e.g. it was since reconfigured from
    /// H.265 to H.264), recover its `cv:camera:{id}` component and resume
    /// analysis. The active backend never changes in-process (A5), so this
    /// is the only in-process path out of an exclusion.
    fn note_codec_supported(&self, camera_id: CameraId) {
        if self.codec_exclusions.lock().remove(&camera_id) {
            // Clears only the codec cause: if the decode-failure cause still
            // holds on the shared signal, the component stays Degraded
            // (core/event-bus.md `HealthSignal` cause aggregation).
            self.camera_health(camera_id).recover_cause(
                CAUSE_CODEC,
                "camera now delivers a codec the active decode backend supports; \
                 CV analysis resumed",
            );
        }
    }

    /// Record a keyframe-decode failure for `camera_id`; at
    /// `decode_failure_threshold` consecutive failures the camera's
    /// `cv:camera:{id}` component degrades (edge-triggered, so a stuck
    /// camera produces one event, not one per keyframe).
    fn note_decode_failure(&self, camera_id: CameraId) {
        counter!("falcon_cv_decode_failures_total",
            "camera" => camera_id.to_string())
        .increment(1);
        let threshold = self.config.decode_failure_threshold;
        if threshold == 0 {
            return;
        }
        let failures = {
            let mut guard = self.decode_health.lock();
            let entry = guard.entry(camera_id).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };
        if failures >= threshold {
            self.camera_health(camera_id).degrade_cause(
                CAUSE_VIDEO_DECODE,
                format!(
                    "{failures} consecutive keyframe decode failures — check camera codec / \
                     stream health (detection.decode_failure_threshold = {threshold})"
                ),
            );
        }
    }

    /// Record a successful decode: reset the consecutive counter and clear
    /// the decode-failure cause on the shared `cv:camera:{id}` signal (the
    /// component recovers only once no other cause holds it Degraded).
    fn note_decode_success(&self, camera_id: CameraId) {
        let failures = {
            let mut guard = self.decode_health.lock();
            match guard.get_mut(&camera_id) {
                Some(entry) => Some(std::mem::take(entry)),
                None => None,
            }
        };
        if let Some(failures) = failures {
            self.camera_health(camera_id).recover_cause(
                CAUSE_VIDEO_DECODE,
                format!("keyframe decoded after {failures} failures"),
            );
        }
    }

    /// Drive the scheduler until `cancel` fires or the keyframe stream ends.
    #[instrument(skip_all)]
    pub async fn run<S>(&self, mut keyframes: S, cancel: CancellationToken) -> Result<(), CvError>
    where
        S: Stream<Item = SchedulerKeyframe> + Unpin + Send,
    {
        info!(
            detector = self.detector.name(),
            "detection scheduler started"
        );
        let mut flush_tick = tokio::time::interval(DEFERRED_FLUSH_INTERVAL);
        flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    debug!("scheduler cancellation requested");
                    return Ok(());
                }
                next = keyframes.next() => match next {
                    None => {
                        info!("keyframe stream ended");
                        return Ok(());
                    }
                    Some(kf) => {
                        if let Err(e) = self.handle_one(&kf).await {
                            warn!(camera_id = %kf.camera_id, error = %e, "keyframe handling failed");
                            counter!("falcon_cv_keyframe_errors_total").increment(1);
                        }
                    }
                },
                _ = flush_tick.tick(), if self.deferred.is_some() => {
                    if let Some(queue) = &self.deferred {
                        queue.flush(&self.detections_repo, &self.faces_repo).await;
                    }
                }
            }
        }
    }

    /// Sampling throttle (cv/pipeline.md Design step 3): drop from
    /// *inference* a keyframe that arrives within `sample_interval` of the
    /// last inferred keyframe for the same camera. Runs AFTER decode and
    /// after the motion sink — it gates inference only ([stream/keyframes]
    /// "Two consumers"). Returns `true` and records `now` as the new
    /// last-inferred time when the keyframe should run inference; returns
    /// `false` (leaving the map untouched) when it should be skipped. A
    /// skipped keyframe never advances the window, so a steady stream is
    /// sampled at roughly one keyframe per `sample_interval` per camera.
    fn should_process(&self, camera_id: CameraId, now: DateTime<Utc>) -> bool {
        if self.config.sample_interval.is_zero() {
            return true;
        }
        let mut guard = self.last_processed.lock();
        match guard.get(&camera_id).copied() {
            // Full-Duration precision: `as_millis()` truncation used to zero
            // out sub-millisecond intervals and silently disable the
            // throttle; only exactly 0 disables it (cv/pipeline.md). A
            // backward wall-clock step (negative elapsed) clamps to zero and
            // is treated as "too soon", matching the previous behavior.
            Some(last)
                if now
                    .signed_duration_since(last)
                    .to_std()
                    .unwrap_or(Duration::ZERO)
                    < self.config.sample_interval =>
            {
                false
            }
            _ => {
                guard.insert(camera_id, now);
                true
            }
        }
    }

    #[instrument(skip(self, kf), fields(camera_id = %kf.camera_id, bytes = kf.payload.len()))]
    async fn handle_one(&self, kf: &SchedulerKeyframe) -> Result<(), CvError> {
        let started = std::time::Instant::now();
        // Codec gate (cv/pipeline.md "Codec capability", D7) — ahead of
        // decode: a codec the backend cannot decode at all is a deployment
        // property (H.265 camera on the CPU backend), not a per-keyframe
        // failure. Excluded loudly once, then skipped silently; returning
        // Ok keeps it out of every failure counter.
        if !self.decoder.supports(kf.codec) {
            self.note_unsupported_codec(kf.camera_id, kf.codec);
            return Ok(());
        }
        self.note_codec_supported(kf.camera_id);
        // Decode-then-throttle (cv/pipeline.md Design, [stream/keyframes]
        // "Two consumers"): EVERY keyframe is decoded exactly once, the
        // image is handed to the motion sink unconditionally, and only then
        // does the sampling throttle gate inference. Throttling before the
        // decode would starve the motion gate of the keyframes between
        // samples — invisible at 0.5-1 Hz keyframe rates, motion-missing on
        // short-GOP cameras.
        let image = match self.decoder.decode(&kf.payload).await {
            Ok(image) => {
                self.note_decode_success(kf.camera_id);
                image
            }
            Err(e) => {
                self.note_decode_failure(kf.camera_id);
                return Err(e);
            }
        };
        if let Some(sink) = &self.motion_sink {
            sink.keyframe_decoded(kf.camera_id, kf.pts, &image);
        }
        // Sampling throttle: gates inference only, never decode and never
        // the motion sink above.
        if !self.should_process(kf.camera_id, self.clock.now()) {
            debug!(camera_id = %kf.camera_id, "keyframe dropped from inference by sampling throttle");
            return Ok(());
        }
        let detect_started = std::time::Instant::now();
        let detections = self.detector.detect(image.clone()).await?;
        histogram!("falcon_cv_detect_seconds", "detector" => self.detector.name())
            .record(detect_started.elapsed().as_secs_f64());
        self.emit_detections(kf.camera_id, detections).await?;
        if self.config.face_enabled {
            if let Err(e) = self.run_face_pipeline(kf.camera_id, image).await {
                warn!(error = %e, "face pipeline failed for keyframe");
            }
        }
        histogram!("falcon_cv_keyframe_total_seconds").record(started.elapsed().as_secs_f64());
        counter!("falcon_cv_keyframes_processed_total").increment(1);
        Ok(())
    }

    async fn emit_detections(
        &self,
        camera_id: CameraId,
        detections: Vec<Detection>,
    ) -> Result<(), CvError> {
        for det in detections {
            if det.confidence < self.config.min_confidence {
                continue;
            }
            let key = (camera_id, det.label.clone());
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
            // Read the position once and use it for BOTH the row and the
            // published envelope, so a segment cut landing between the two
            // cannot make a subscriber and the database disagree about which
            // footage the same event id refers to.
            let (recording_id, segment_id) = self.footage_for(camera_id);
            let row = DetectionEventRow {
                id: EventId::new(),
                camera_id,
                recording_id,
                segment_id,
                occurred_at: self.clock.now(),
                label: det.label.clone(),
                confidence: det.confidence,
                bbox: det.bbox.as_array(),
                acknowledged_at: None,
            };
            if let Err(e) = self.detections_repo.insert(&row).await {
                match &self.deferred {
                    Some(queue) => {
                        warn!(error = %e, row_id = %row.id,
                            "detection insert failed; deferring row for retry");
                        queue.enqueue(DeferredWrite::Detection(row.clone()));
                    }
                    // Nothing persisted, nothing published: the debounce is
                    // NOT armed, so the next detection is not suppressed.
                    None => return Err(e.into()),
                }
            }
            // Arm the debounce only now — after the row was persisted (or
            // enqueued for deferred retry, which still publishes below). The
            // `last_emit` entry records the last EMISSION (cv/pipeline.md
            // step 6), so a failed, unqueued insert must not arm it.
            self.last_emit.lock().insert(key, now);
            // Publish the envelope with the persisted row's identity so a
            // subscriber's Event.id matches the DB row (correlation /
            // acknowledgeDetection). See api/graphql.md. The event publishes
            // even when the row was deferred: alert timeliness beats
            // row/event consistency — `acknowledgeDetection` may transiently
            // 404 until the deferred row flushes (cv/pipeline.md Decision).
            self.event_bus.publish(Event::with_identity(
                row.id,
                row.occurred_at,
                EventPayload::DetectionEvent(DetectionEvent {
                    camera_id,
                    recording_id,
                    segment_id,
                    label: det.label.clone(),
                    confidence: det.confidence,
                    bbox: det.bbox.as_array(),
                }),
            ));
            counter!("falcon_cv_detection_events_total",
                "label" => det.label.clone())
            .increment(1);
        }
        Ok(())
    }

    async fn run_face_pipeline(
        &self,
        camera_id: CameraId,
        image: DynamicImage,
    ) -> Result<(), CvError> {
        let (Some(detector), Some(embedder), Some(matcher)) =
            (&self.face_detector, &self.face_embedder, &self.face_matcher)
        else {
            return Ok(());
        };
        let faces = detector.detect_faces(image.clone()).await?;
        let mut emitted = 0usize;
        for face in faces.into_iter().take(self.config.max_faces_per_frame) {
            let crop = crop_face(&image, &face.bbox);
            let embedding = embedder.embed(crop).await?;
            let Some(m) = matcher.match_face(&embedding).await? else {
                continue;
            };
            let identity = self.faces_repo.get_identity(m.identity_id).await?;
            let name = identity
                .map(|i| i.name)
                .unwrap_or_else(|| "unknown".to_string());
            let now = self.clock.now();
            // One read for both the row and the envelope, as in
            // `emit_detections`.
            let (recording_id, segment_id) = self.footage_for(camera_id);
            let row = FaceMatchRow {
                id: EventId::new(),
                camera_id,
                recording_id,
                segment_id,
                identity_id: m.identity_id,
                enrollment_id: m.enrollment_id,
                occurred_at: now,
                similarity: m.similarity,
                bbox: face.bbox.as_array(),
                acknowledged_at: None,
            };
            if let Err(e) = self.faces_repo.record_match(&row).await {
                match &self.deferred {
                    Some(queue) => {
                        warn!(error = %e, row_id = %row.id,
                            "face match insert failed; deferring row for retry");
                        queue.enqueue(DeferredWrite::FaceMatch(row.clone()));
                    }
                    None => return Err(e.into()),
                }
            }
            // Publish with the persisted row's identity (see api/graphql.md);
            // deferred rows still publish immediately (see emit_detections).
            self.event_bus.publish(Event::with_identity(
                row.id,
                row.occurred_at,
                EventPayload::FaceMatchEvent(FaceMatchEvent {
                    camera_id,
                    recording_id,
                    segment_id,
                    identity_id: m.identity_id,
                    enrollment_id: m.enrollment_id,
                    identity_name: name,
                    similarity: m.similarity,
                    bbox: face.bbox.as_array(),
                }),
            ));
            emitted += 1;
        }
        if emitted > 0 {
            counter!("falcon_cv_face_matches_total").increment(emitted as u64);
        }
        Ok(())
    }
}

fn crop_face(image: &DynamicImage, bbox: &crate::detector::BoundingBox) -> DynamicImage {
    let w = image.width() as f32;
    let h = image.height() as f32;
    let x0 = bbox.xmin.max(0.0).min(w - 1.0).round() as u32;
    let y0 = bbox.ymin.max(0.0).min(h - 1.0).round() as u32;
    let x1 = bbox.xmax.max(0.0).min(w).round() as u32;
    let y1 = bbox.ymax.max(0.0).min(h).round() as u32;
    if x1 <= x0 || y1 <= y0 {
        return image.clone();
    }
    image.crop_imm(x0, y0, x1 - x0, y1 - y0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::Arc;

    use chrono::Utc;
    use falcon_core::{
        BroadcastEventBus, CameraId, EventBus, EventPayload, RecordingCursors, RecordingId,
        SegmentId, WallClock,
    };
    use falcon_db::{
        FaceEnrollment, FaceIdentity, FaceRepo, Pool, SqlxDetectionRepo, SqlxFaceRepo,
    };
    use futures::stream;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::decoder::ConstantDecoder;
    use crate::detector::{BoundingBox, Detection, StubObjectDetector};
    use crate::face::{FaceDetection, StubFaceDetector, StubFaceEmbedder};
    use crate::matcher::CosineFaceMatcher;

    fn detection(label: &str, conf: f32) -> Detection {
        Detection {
            label: label.into(),
            confidence: conf,
            bbox: BoundingBox {
                xmin: 0.0,
                ymin: 0.0,
                xmax: 10.0,
                ymax: 10.0,
            },
        }
    }

    async fn scheduler_with(
        detector: Arc<dyn ObjectDetector>,
        face_detector: Option<Arc<dyn FaceDetector>>,
        face_embedder: Option<Arc<dyn FaceEmbedder>>,
        face_matcher: Option<Arc<dyn FaceMatcher>>,
        debounce: Duration,
    ) -> (
        DetectionScheduler,
        Arc<dyn DetectionRepo>,
        Arc<dyn FaceRepo>,
        Arc<dyn EventBus>,
    ) {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let detections: Arc<dyn DetectionRepo> = Arc::new(SqlxDetectionRepo::new(pool.clone()));
        let faces: Arc<dyn FaceRepo> = Arc::new(SqlxFaceRepo::new(pool));
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                event_debounce: debounce,
                min_confidence: 0.5,
                face_enabled: face_detector.is_some(),
                max_faces_per_frame: 4,
                decode_failure_threshold: 10,
            },
            Arc::new(ConstantDecoder::default()),
            detector,
            face_detector,
            face_embedder,
            face_matcher,
            detections.clone(),
            faces.clone(),
            bus.clone(),
            WallClock::shared(),
        );
        (scheduler, detections, faces, bus)
    }

    #[tokio::test]
    async fn detection_events_persisted_and_published() {
        let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![
            detection("person", 0.9),
            detection("car", 0.8),
        ]));
        let (scheduler, det_repo, _face_repo, bus) =
            scheduler_with(detector, None, None, None, Duration::from_millis(0)).await;
        let mut sub = bus.subscribe();
        let camera_id = CameraId::new();
        let keyframes = stream::iter(vec![SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"key"),
            pts: Duration::ZERO,
        }]);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            // Allow some events to fire then cancel.
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });
        scheduler.run(keyframes, cancel).await.unwrap();
        let rows = det_repo
            .list(&falcon_db::DetectionFilter::default(), 10, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);

        let mut received = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::DetectionEvent(d) = evt.payload {
                received.push(d.label);
            }
        }
        assert!(received.contains(&"person".to_string()));
        assert!(received.contains(&"car".to_string()));
    }

    /// Drive one keyframe through a scheduler wired to `cursors` and return
    /// the persisted rows plus the published detection events.
    async fn run_one_keyframe(
        cursors: Option<RecordingCursors>,
        camera_id: CameraId,
    ) -> (Vec<DetectionEventRow>, Vec<DetectionEvent>) {
        let detector: Arc<dyn ObjectDetector> =
            Arc::new(StubObjectDetector::new(vec![detection("person", 0.9)]));
        let (mut scheduler, det_repo, _faces, bus) =
            scheduler_with(detector, None, None, None, Duration::from_millis(0)).await;
        if let Some(cursors) = cursors {
            scheduler = scheduler.with_recording_cursors(cursors);
        }
        let mut sub = bus.subscribe();
        let keyframes = stream::iter(vec![SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"key"),
            pts: Duration::ZERO,
        }]);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });
        scheduler.run(keyframes, cancel).await.unwrap();

        let rows = det_repo
            .list(&falcon_db::DetectionFilter::default(), 10, 0)
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::DetectionEvent(d) = evt.payload {
                events.push(d);
            }
        }
        (rows, events)
    }

    /// The gap this whole seam exists to close: before it, every detection
    /// was written with `recording_id: None, segment_id: None`, so an
    /// operator could never resolve an event to the video it came from.
    #[tokio::test]
    async fn detections_are_stamped_with_the_footage_being_recorded() {
        let camera_id = CameraId::new();
        let recording_id = RecordingId::new();
        let segment_id = SegmentId::new();
        let cursors = RecordingCursors::new();
        cursors.open(camera_id, recording_id, segment_id);

        let (rows, events) = run_one_keyframe(Some(cursors), camera_id).await;

        let row = rows.first().expect("one detection row");
        assert_eq!(row.recording_id, Some(recording_id));
        assert_eq!(row.segment_id, Some(segment_id));

        let event = events.first().expect("one published detection");
        assert_eq!(event.recording_id, Some(recording_id));
        assert_eq!(event.segment_id, Some(segment_id));
    }

    /// A camera that is not recording still produces events; they are just
    /// honestly unlinked. Linkage is an enrichment, never a precondition.
    #[tokio::test]
    async fn detections_from_a_camera_that_is_not_recording_are_unlinked() {
        let camera_id = CameraId::new();
        // Cursors exist, but hold a position for a DIFFERENT camera.
        let cursors = RecordingCursors::new();
        cursors.open(CameraId::new(), RecordingId::new(), SegmentId::new());

        let (rows, events) = run_one_keyframe(Some(cursors), camera_id).await;

        let row = rows.first().expect("one detection row");
        assert_eq!(row.recording_id, None);
        assert_eq!(row.segment_id, None);
        assert_eq!(events.first().expect("published").recording_id, None);
    }

    /// No cursors wired at all -- the pre-existing behaviour, which must
    /// keep working so every caller that does not opt in stays correct.
    #[tokio::test]
    async fn detections_without_cursors_behave_exactly_as_before() {
        let (rows, events) = run_one_keyframe(None, CameraId::new()).await;
        let row = rows.first().expect("one detection row");
        assert_eq!(row.recording_id, None);
        assert_eq!(row.segment_id, None);
        assert_eq!(events.first().expect("published").segment_id, None);
    }

    /// The row and the published envelope carry the same event id, so they
    /// must not disagree about which footage that id refers to -- a
    /// subscriber and a later query would resolve the same event to
    /// different video.
    #[tokio::test]
    async fn the_row_and_the_event_never_disagree_about_the_footage() {
        let camera_id = CameraId::new();
        let cursors = RecordingCursors::new();
        cursors.open(camera_id, RecordingId::new(), SegmentId::new());

        let (rows, events) = run_one_keyframe(Some(cursors), camera_id).await;
        let row = rows.first().expect("row");
        let event = events.first().expect("event");
        assert_eq!(row.recording_id, event.recording_id);
        assert_eq!(row.segment_id, event.segment_id);
    }

    #[tokio::test]
    async fn debounce_suppresses_repeated_labels() {
        let detector: Arc<dyn ObjectDetector> =
            Arc::new(StubObjectDetector::new(vec![detection("person", 0.9)]));
        let (scheduler, det_repo, _faces, _bus) =
            scheduler_with(detector, None, None, None, Duration::from_secs(60)).await;
        let camera_id = CameraId::new();
        let keyframes = stream::iter(vec![
            SchedulerKeyframe {
                camera_id,
                codec: KeyframeCodec::H264,
                payload: bytes::Bytes::from_static(b"a"),
                pts: Duration::ZERO,
            },
            SchedulerKeyframe {
                camera_id,
                codec: KeyframeCodec::H264,
                payload: bytes::Bytes::from_static(b"b"),
                pts: Duration::ZERO,
            },
            SchedulerKeyframe {
                camera_id,
                codec: KeyframeCodec::H264,
                payload: bytes::Bytes::from_static(b"c"),
                pts: Duration::ZERO,
            },
        ]);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });
        scheduler.run(keyframes, cancel).await.unwrap();
        let rows = det_repo
            .list(&falcon_db::DetectionFilter::default(), 10, 0)
            .await
            .unwrap();
        // Despite 3 keyframes, only one detection persisted due to debounce.
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn face_pipeline_emits_match_event() {
        let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![]));
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let face_repo: Arc<dyn FaceRepo> = Arc::new(SqlxFaceRepo::new(pool.clone()));
        let identity = FaceIdentity {
            id: falcon_core::FaceIdentityId::new(),
            name: "Alice".into(),
            description: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        face_repo.create_identity(&identity).await.unwrap();
        let enrollment = FaceEnrollment {
            id: falcon_core::FaceEnrollmentId::new(),
            identity_id: identity.id,
            embedding: vec![1.0, 0.0, 0.0, 0.0],
            source_storage_key: None,
            created_at: Utc::now(),
        };
        face_repo.add_enrollment(&enrollment).await.unwrap();

        let face_detector: Arc<dyn FaceDetector> = Arc::new(StubFaceDetector {
            faces: vec![FaceDetection {
                bbox: BoundingBox {
                    xmin: 0.0,
                    ymin: 0.0,
                    xmax: 50.0,
                    ymax: 50.0,
                },
                confidence: 0.95,
                landmarks: None,
            }],
        });
        let face_embedder: Arc<dyn FaceEmbedder> = Arc::new(StubFaceEmbedder::one_hot(4, 0));
        let matcher = CosineFaceMatcher::new(face_repo.clone(), 0.9);
        matcher.refresh().await.unwrap();
        let face_matcher: Arc<dyn FaceMatcher> = Arc::new(matcher);

        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                face_enabled: true,
                event_debounce: Duration::from_millis(0),
                min_confidence: 0.5,
                max_faces_per_frame: 4,
                decode_failure_threshold: 10,
            },
            Arc::new(ConstantDecoder::default()),
            detector,
            Some(face_detector),
            Some(face_embedder),
            Some(face_matcher),
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            face_repo.clone(),
            bus.clone(),
            WallClock::shared(),
        );
        let mut sub = bus.subscribe();
        let camera_id = CameraId::new();
        let keyframes = stream::iter(vec![SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::ZERO,
        }]);
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_clone.cancel();
        });
        scheduler.run(keyframes, cancel).await.unwrap();

        let mut got_match = false;
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if let EventPayload::FaceMatchEvent(m) = &evt.payload {
                assert_eq!(m.identity_name, "Alice");
                got_match = true;
            }
        }
        assert!(got_match);
        let matches = face_repo
            .list_matches_for_identity(identity.id, 10, 0)
            .await
            .unwrap();
        assert_eq!(matches.len(), 1);
    }

    /// Decoder failing the first `fail_first` calls, succeeding afterwards.
    struct FlakyDecoder {
        fail_first: usize,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl KeyframeDecoder for FlakyDecoder {
        async fn decode(&self, _payload: &[u8]) -> Result<DynamicImage, CvError> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < self.fail_first {
                Err(CvError::NalDecode("synthetic decode failure".into()))
            } else {
                Ok(DynamicImage::new_rgb8(4, 4))
            }
        }
        fn supports(&self, _codec: KeyframeCodec) -> bool {
            true
        }
        fn name(&self) -> &'static str {
            "flaky"
        }
    }

    /// S48: crossing `decode_failure_threshold` consecutive decode failures
    /// publishes exactly one `cv:camera:{id}` Degraded event, and the first
    /// successful decode afterwards publishes exactly one Up.
    #[tokio::test]
    async fn consecutive_decode_failures_degrade_then_recover() {
        use falcon_core::{HealthStatus, SystemHealthEvent};

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 3,
            },
            Arc::new(FlakyDecoder {
                fail_first: 5,
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            Arc::new(StubObjectDetector::new(vec![])),
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus.clone(),
            WallClock::shared(),
        );

        let camera_id = CameraId::new();
        // 5 failures (threshold 3 → one Degraded at #3, none at #4/#5), then
        // 2 successes (one Up at the first).
        let keyframes = stream::iter((0..7).map(move |_| SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::ZERO,
        }));
        scheduler
            .run(keyframes, CancellationToken::new())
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
        assert_eq!(statuses, vec![HealthStatus::Degraded, HealthStatus::Up]);
    }

    /// Scripted decoder: pops one result per decode call; `supports` only
    /// H.264 (the CPU backend's capability).
    struct ScriptedDecoder {
        // true = decode succeeds, false = decode fails.
        script: parking_lot::Mutex<std::collections::VecDeque<bool>>,
    }

    impl ScriptedDecoder {
        fn new(script: impl IntoIterator<Item = bool>) -> Self {
            Self {
                script: parking_lot::Mutex::new(script.into_iter().collect()),
            }
        }
    }

    #[async_trait::async_trait]
    impl KeyframeDecoder for ScriptedDecoder {
        async fn decode(&self, _payload: &[u8]) -> Result<DynamicImage, CvError> {
            if self.script.lock().pop_front().unwrap_or(true) {
                Ok(DynamicImage::new_rgb8(4, 4))
            } else {
                Err(CvError::NalDecode("scripted decode failure"))
            }
        }
        fn supports(&self, codec: KeyframeCodec) -> bool {
            matches!(codec, KeyframeCodec::H264)
        }
        fn name(&self) -> &'static str {
            "scripted"
        }
    }

    /// The multi-instance `HealthSignal` defect (post-integration review):
    /// the decode-failure path and the codec gate used to hold SEPARATE
    /// `cv:camera:{id}` signal instances. The interleaving
    /// `decode failures → unsupported codec → supported codec → decode
    /// failures again` then published a double Degraded, a premature Up
    /// (while decode was still failing), and finally swallowed the renewed
    /// degradation forever. With one shared signal and per-path causes the
    /// component publishes exactly Degraded, Up, Degraded.
    #[tokio::test]
    async fn decode_and_codec_paths_share_one_camera_signal() {
        use falcon_core::{HealthStatus, SystemHealthEvent};

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        // Script: 3 H.264 decode failures (threshold 3 → Degraded), then —
        // after 2 H.265 keyframes that never reach the decoder — 1 success
        // (recovers the decode cause → Up, the codec cause being already
        // clear), then 3 failures again (→ Degraded re-published).
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 3,
            },
            Arc::new(ScriptedDecoder::new([
                false, false, false, true, false, false, false,
            ])),
            Arc::new(StubObjectDetector::new(vec![])),
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus.clone(),
            WallClock::shared(),
        );

        let camera_id = CameraId::new();
        let kf = move |codec| SchedulerKeyframe {
            camera_id,
            codec,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::ZERO,
        };
        let keyframes = stream::iter(
            std::iter::repeat_n(KeyframeCodec::H264, 3) // decode failures → Degraded
                .chain(std::iter::repeat_n(KeyframeCodec::H265, 2)) // excluded, no double event
                .chain(std::iter::repeat_n(KeyframeCodec::H264, 1)) // decode ok → Up
                .chain(std::iter::repeat_n(KeyframeCodec::H264, 3)) // failures → Degraded again
                .map(kf)
                .collect::<Vec<_>>(),
        );
        scheduler
            .run(keyframes, CancellationToken::new())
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
            vec![
                HealthStatus::Degraded,
                HealthStatus::Up,
                HealthStatus::Degraded,
            ],
            "one shared signal: no double Degraded at the codec exclusion, no \
             premature Up while decode still fails, and the renewed decode \
             degradation must re-publish"
        );
    }

    /// `forget_camera` clears every per-camera map entry and recovers the
    /// degradation this scheduler holds, so runtime camera removal leaves no
    /// stale throttle/debounce/health state behind (cv/pipeline.md).
    #[tokio::test]
    async fn forget_camera_clears_state_and_recovers_health() {
        use falcon_core::{HealthStatus, SystemHealthEvent};

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::from_millis(500),
                event_debounce: Duration::from_secs(60),
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 2,
            },
            Arc::new(ScriptedDecoder::new([false, false, true])),
            Arc::new(StubObjectDetector::new(vec![])),
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus.clone(),
            WallClock::shared(),
        );
        let camera_id = CameraId::new();
        // Two decode failures degrade (threshold 2) and one success recovers
        // (populating the sampling-throttle map); the trailing H.265
        // keyframe re-degrades via the codec gate — the standing state
        // `forget_camera` must clear and recover.
        let keyframes = stream::iter(
            [
                KeyframeCodec::H264,
                KeyframeCodec::H264,
                KeyframeCodec::H264,
                KeyframeCodec::H265,
            ]
            .into_iter()
            .map(move |codec| SchedulerKeyframe {
                camera_id,
                codec,
                payload: bytes::Bytes::from_static(b"k"),
                pts: Duration::ZERO,
            })
            .collect::<Vec<_>>(),
        );
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();
        assert!(!scheduler.decode_health.lock().is_empty());
        assert!(!scheduler.codec_exclusions.lock().is_empty());
        assert!(!scheduler.last_processed.lock().is_empty());

        scheduler.forget_camera(camera_id);
        assert!(scheduler.decode_health.lock().is_empty());
        assert!(scheduler.codec_exclusions.lock().is_empty());
        assert!(scheduler.last_processed.lock().is_empty());
        assert!(scheduler.last_emit.lock().is_empty());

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
            vec![
                HealthStatus::Degraded,
                HealthStatus::Up,
                HealthStatus::Degraded,
                HealthStatus::Up,
            ],
            "removal recovers the standing codec degradation exactly once"
        );
    }

    /// Deterministic hand-rolled clock: each `now()` call advances virtual
    /// time by a fixed step. `falcon-core` gains a shared `TestClock` in S25;
    /// until then this local stand-in drives the throttle without real sleeps.
    struct StepClock {
        start: DateTime<Utc>,
        step_ms: i64,
        calls: std::sync::atomic::AtomicI64,
    }

    impl StepClock {
        fn new(step_ms: i64) -> Self {
            Self {
                start: DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                step_ms,
                calls: std::sync::atomic::AtomicI64::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl Clock for StepClock {
        fn now(&self) -> DateTime<Utc> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.start + chrono::Duration::milliseconds(self.step_ms * n)
        }
        async fn sleep(&self, _dur: Duration) {}
    }

    /// Object detector that counts how many times inference ran and returns no
    /// detections (so the scheduler never re-consults the clock for
    /// `occurred_at`, keeping exactly one `now()` call per keyframe).
    #[derive(Default)]
    struct CountingDetector {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ObjectDetector for CountingDetector {
        async fn detect(&self, _image: DynamicImage) -> Result<Vec<Detection>, CvError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn labels(&self) -> &[&'static str] {
            &[]
        }
        fn name(&self) -> &'static str {
            "counting"
        }
    }

    /// cv/pipeline.md step 6: the `last_emit` debounce entry records the last
    /// EMISSION. A failed insert with no deferred queue emits nothing, so it
    /// must not arm the debounce — otherwise one DB hiccup suppresses the
    /// next detection for the whole window despite nothing being persisted
    /// or published.
    #[tokio::test]
    async fn failed_insert_without_deferred_queue_does_not_arm_debounce() {
        let detector: Arc<dyn ObjectDetector> =
            Arc::new(StubObjectDetector::new(vec![detection("person", 0.9)]));
        let mut det_repo = falcon_db::MockDetectionRepo::new();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_clone = calls.clone();
        // First insert fails (synthetic outage); the second succeeds.
        det_repo.expect_insert().returning(move |_| {
            let n = calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0 {
                Err(falcon_db::DbError::InvalidRow {
                    entity: "detection_event",
                    source: "synthetic outage".into(),
                })
            } else {
                Ok(())
            }
        });
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                event_debounce: Duration::from_secs(60),
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 10,
            },
            Arc::new(ConstantDecoder::default()),
            detector,
            None,
            None,
            None,
            Arc::new(det_repo),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus,
            WallClock::shared(),
        );
        let camera_id = CameraId::new();
        let keyframes = stream::iter((0..2).map(move |_| SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::ZERO,
        }));
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the second detection must be re-attempted: a failed, unqueued \
             insert emitted nothing and must not arm the debounce"
        );
    }

    /// cv/pipeline.md: only `sample_interval = 0` disables the throttle. A
    /// sub-millisecond interval must still throttle — `as_millis()`
    /// truncation used to zero it out and process every keyframe.
    #[tokio::test]
    async fn sub_millisecond_sample_interval_still_throttles() {
        /// Deterministic clock advancing 100µs per `now()` call.
        struct MicroStepClock {
            start: DateTime<Utc>,
            calls: std::sync::atomic::AtomicI64,
        }
        #[async_trait::async_trait]
        impl Clock for MicroStepClock {
            fn now(&self) -> DateTime<Utc> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.start + chrono::Duration::microseconds(100 * n)
            }
            async fn sleep(&self, _dur: Duration) {}
        }

        let detector = Arc::new(CountingDetector::default());
        let calls = detector.calls.clone();
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::from_micros(500),
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 10,
            },
            Arc::new(ConstantDecoder::default()),
            detector,
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus,
            Arc::new(MicroStepClock {
                start: DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                calls: std::sync::atomic::AtomicI64::new(0),
            }),
        );
        let camera_id = CameraId::new();
        // 10 keyframes land at t = 0, 100, …, 900µs; at a 500µs interval only
        // those ≥500µs after the last processed one may run inference.
        let keyframes = stream::iter((0..10).map(move |_| SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::ZERO,
        }));
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();
        let inferences = calls.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (1..=3).contains(&inferences),
            "a 500µs interval must throttle 10 keyframes spanning ~1ms to \
             1..=3 inferences, got {inferences}"
        );
    }

    /// S18 verification (SLICES.md): 10 keyframes spanning ~1s at a 500ms
    /// `sample_interval` yield at most 3 inferences. Uses `StepClock` so the
    /// per-camera pre-inference throttle is exercised deterministically without
    /// real time. With the empty-detection detector the scheduler calls
    /// `clock.now()` exactly once per keyframe (the throttle), so the 10
    /// keyframes land at t = 0,100,…,900ms and only those ≥500ms apart from
    /// the last processed one run inference.
    #[tokio::test]
    async fn sampling_throttle_bounds_inferences_per_camera() {
        let detector = Arc::new(CountingDetector::default());
        let calls = detector.calls.clone();
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::from_millis(500),
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 10,
            },
            Arc::new(ConstantDecoder::default()),
            detector,
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus,
            Arc::new(StepClock::new(100)),
        );

        let camera_id = CameraId::new();
        let keyframes = stream::iter((0..10).map(move |_| SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::ZERO,
        }));
        // Stream ends after 10 items, so run returns without cancellation.
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();

        let inferences = calls.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (1..=3).contains(&inferences),
            "expected 1..=3 inferences for 10 keyframes at 500ms interval, got {inferences}"
        );
    }

    /// Records every (camera, pts) handed to the motion sink.
    #[derive(Default)]
    struct RecordingSink {
        seen: parking_lot::Mutex<Vec<(CameraId, Duration)>>,
    }

    impl DecodedKeyframeSink for RecordingSink {
        fn keyframe_decoded(&self, camera_id: CameraId, pts: Duration, _image: &DynamicImage) {
            self.seen.lock().push((camera_id, pts));
        }
    }

    /// S64 short-GOP fixture ([stream/keyframes] "Two consumers"): keyframes
    /// every 100ms against a 500ms `detection.interval`. The motion sink must
    /// see EVERY keyframe (decode-then-throttle) while inference stays
    /// throttled to 1..=3 runs — the exact ordering that would silently miss
    /// motion if the throttle sat in front of the decode.
    #[tokio::test]
    async fn short_gop_gate_sees_every_keyframe_while_inference_is_throttled() {
        let detector = Arc::new(CountingDetector::default());
        let calls = detector.calls.clone();
        let sink = Arc::new(RecordingSink::default());
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::from_millis(500),
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 10,
            },
            Arc::new(ConstantDecoder::default()),
            detector,
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus,
            Arc::new(StepClock::new(100)),
        )
        .with_motion_sink(sink.clone());

        let camera_id = CameraId::new();
        // A 100ms GOP: media timestamps 0, 100, ..., 900ms.
        let keyframes = stream::iter((0..10u64).map(move |i| SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::from_millis(i * 100),
        }));
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();

        let seen = sink.seen.lock();
        assert_eq!(
            seen.len(),
            10,
            "the motion sink must see every keyframe, got {}",
            seen.len()
        );
        let expected: Vec<(CameraId, Duration)> = (0..10u64)
            .map(|i| (camera_id, Duration::from_millis(i * 100)))
            .collect();
        assert_eq!(
            *seen, expected,
            "sink must see keyframes in order with their PTS"
        );
        let inferences = calls.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (1..=3).contains(&inferences),
            "inference must stay throttled to 1..=3 of the 10 keyframes, got {inferences}"
        );
    }

    /// H.264-only decoder double for the codec gate (mirrors the production
    /// CPU backend's capability): counts decode calls and always succeeds,
    /// so any decode attempt on an unsupported-codec keyframe is visible as
    /// a nonzero count.
    struct H264OnlyDecoder {
        decodes: std::sync::atomic::AtomicUsize,
    }

    impl H264OnlyDecoder {
        fn new() -> Self {
            Self {
                decodes: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait::async_trait]
    impl KeyframeDecoder for H264OnlyDecoder {
        async fn decode(&self, _payload: &[u8]) -> Result<DynamicImage, CvError> {
            self.decodes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(DynamicImage::new_rgb8(4, 4))
        }
        fn supports(&self, codec: KeyframeCodec) -> bool {
            matches!(codec, KeyframeCodec::H264)
        }
        fn name(&self) -> &'static str {
            "h264only"
        }
    }

    /// S63 codec gate (cv/pipeline.md D7): a burst of H.265 keyframes
    /// against the CPU backend excludes the camera exactly once — one
    /// `cv:camera:{id}` Degraded event, zero decode attempts, zero
    /// decode-failure accounting — and H.264 keyframes from the same
    /// camera afterwards recover the component and run analysis normally.
    /// No per-keyframe failure storm: `decode_failure_threshold` is set
    /// BELOW the number of H.265 keyframes, so if the gate misrouted them
    /// into the decode-failure path this test would see extra events.
    #[tokio::test]
    async fn hevc_on_cpu_backend_is_excluded_once_then_h264_recovers() {
        use falcon_core::{HealthStatus, SystemHealthEvent};

        let decoder = Arc::new(H264OnlyDecoder::new());
        let detector = Arc::new(CountingDetector::default());
        let inference_calls = detector.calls.clone();
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                // Below the H.265 keyframe count: misrouting the gate into
                // the decode-failure path would degrade via that path too.
                decode_failure_threshold: 3,
            },
            decoder.clone(),
            detector,
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus.clone(),
            WallClock::shared(),
        );

        let camera_id = CameraId::new();
        // 5 H.265 keyframes (excluded at the first), then 2 H.264 (analysis
        // resumes at the first — the camera was "reconfigured").
        let keyframes = stream::iter(
            (0..5)
                .map(|_| KeyframeCodec::H265)
                .chain((0..2).map(|_| KeyframeCodec::H264))
                .map(move |codec| SchedulerKeyframe {
                    camera_id,
                    codec,
                    payload: bytes::Bytes::from_static(b"k"),
                    pts: Duration::ZERO,
                })
                .collect::<Vec<_>>(),
        );
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(
            decoder.decodes.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "H.265 keyframes must never reach the decoder; only the 2 H.264 ones decode"
        );
        assert_eq!(
            inference_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "analysis must resume for the H.264 keyframes"
        );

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
            vec![HealthStatus::Degraded, HealthStatus::Up],
            "exactly one exclusion Degraded (5 H.265 keyframes, no storm) and one \
             recovery Up when the camera delivered H.264"
        );
    }

    /// S63: an H.264 camera on the CPU backend is byte-for-byte unaffected
    /// by the codec gate — no exclusion event, every keyframe decoded.
    #[tokio::test]
    async fn h264_on_cpu_backend_is_unaffected_by_the_codec_gate() {
        let decoder = Arc::new(H264OnlyDecoder::new());
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 3,
            },
            decoder.clone(),
            Arc::new(StubObjectDetector::new(vec![])),
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus.clone(),
            WallClock::shared(),
        );
        let camera_id = CameraId::new();
        let keyframes = stream::iter((0..4).map(move |_| SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::ZERO,
        }));
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            decoder.decodes.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "every H.264 keyframe decodes"
        );
        let evt = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await;
        assert!(
            evt.is_err(),
            "no health event may be published for a fully supported camera"
        );
    }

    /// S63: every codec-gate skip is counted
    /// (`falcon_cv_unsupported_codec_keyframes_total{camera, codec}`,
    /// core/observability.md), while the `cv:camera:{id}` degradation fires
    /// exactly once — ongoing exclusion is visible from metrics alone, but
    /// never a per-keyframe event storm.
    #[tokio::test]
    async fn unsupported_codec_skips_are_counted_but_degrade_once() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let mut sub = bus.subscribe();
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 3,
            },
            Arc::new(H264OnlyDecoder::new()),
            Arc::new(StubObjectDetector::new(vec![])),
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus.clone(),
            WallClock::shared(),
        );
        let camera_id = CameraId::new();

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            scheduler.note_unsupported_codec(camera_id, KeyframeCodec::H265);
            scheduler.note_unsupported_codec(camera_id, KeyframeCodec::H265);
            scheduler.note_unsupported_codec(camera_id, KeyframeCodec::H265);
        });

        let counters: Vec<(String, String, u64)> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter_map(|(key, _unit, _desc, value)| {
                let (kind, key) = key.into_parts();
                if kind != metrics_util::MetricKind::Counter
                    || key.name() != "falcon_cv_unsupported_codec_keyframes_total"
                {
                    return None;
                }
                let label = |name: &str| {
                    key.labels()
                        .find(|l| l.key() == name)
                        .map(|l| l.value().to_owned())
                };
                match value {
                    DebugValue::Counter(v) => Some((label("camera")?, label("codec")?, v)),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(
            counters,
            vec![(camera_id.to_string(), "h265".to_owned(), 3)],
            "every skip counts, labelled by camera and codec"
        );

        let mut health_events = 0;
        while let Ok(Some(evt)) = tokio::time::timeout(
            Duration::from_millis(20),
            tokio_stream::StreamExt::next(&mut sub),
        )
        .await
        {
            if matches!(evt.payload, EventPayload::SystemHealth(_)) {
                health_events += 1;
            }
        }
        assert_eq!(
            health_events, 1,
            "three skips, exactly one Degraded event — never an event per keyframe"
        );
    }

    /// A keyframe that fails to decode never reaches the motion sink: the
    /// gate diffs decoded pixels, and a decode failure is handled by the
    /// existing per-camera degradation path instead.
    #[tokio::test]
    async fn decode_failure_does_not_reach_the_motion_sink() {
        let sink = Arc::new(RecordingSink::default());
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let scheduler = DetectionScheduler::new(
            SchedulerConfig {
                sample_interval: Duration::ZERO,
                event_debounce: Duration::ZERO,
                min_confidence: 0.5,
                face_enabled: false,
                max_faces_per_frame: 4,
                decode_failure_threshold: 0,
            },
            Arc::new(FlakyDecoder {
                fail_first: 1,
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            Arc::new(StubObjectDetector::new(vec![])),
            None,
            None,
            None,
            Arc::new(SqlxDetectionRepo::new(pool.clone())),
            Arc::new(SqlxFaceRepo::new(pool)),
            bus,
            WallClock::shared(),
        )
        .with_motion_sink(sink.clone());

        let camera_id = CameraId::new();
        let keyframes = stream::iter((0..2u64).map(move |i| SchedulerKeyframe {
            camera_id,
            codec: KeyframeCodec::H264,
            payload: bytes::Bytes::from_static(b"k"),
            pts: Duration::from_millis(i * 100),
        }));
        scheduler
            .run(keyframes, CancellationToken::new())
            .await
            .unwrap();

        let seen = sink.seen.lock();
        assert_eq!(
            *seen,
            vec![(camera_id, Duration::from_millis(100))],
            "only the successfully decoded keyframe reaches the sink"
        );
    }
}
