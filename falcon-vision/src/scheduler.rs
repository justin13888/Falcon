//! Detection scheduler.
//!
//! Subscribes to a `KeyframeNotice` stream coming from `falcon-ingest`'s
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

mod decode_health;
mod faces;
mod keyframe;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use falcon_core::{
    CameraId, Clock, DetectionSink, EventBus, FaceGallery, HealthRegistry, HealthSignal,
    RecordingCursors, RecordingId, SegmentId,
};
use futures::{Stream, StreamExt as _};
use image::DynamicImage;
use jiff::Timestamp;
use metrics::counter;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, instrument, warn};

use crate::decoder::{KeyframeCodec, KeyframeDecoder};
use crate::deferred::DeferredWriteQueue;
use crate::detector::ObjectDetector;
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
/// Mirrors `falcon_ingest::KeyframeNotice` but avoids a dependency cycle.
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
    /// motion-gate sink, whose late-motion report and cooldown run on PTS
    /// ([stream/recording] `LumaDeltaGate`). Not consulted by inference.
    pub pts: Duration,
}

/// Consumer of every decoded keyframe, upstream of the sampling throttle.
///
/// The production implementation adapts the per-camera `LumaDeltaGate`
/// ([stream/recording] D8): the gate never decodes its own keyframes, it
/// rides the one decode this scheduler already performs. Defined here (and
/// mirrored, like [`SchedulerKeyframe`]) so the scheduler names no gate type;
/// the composition root bridges the two.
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
    /// Where detections and face matches are persisted
    /// (adr/0029-crate-topology.pkl `DetectionSink` port).
    sink: Arc<dyn DetectionSink>,
    /// Enrolled identities, for naming a face match.
    gallery: Arc<dyn FaceGallery>,
    event_bus: Arc<dyn EventBus>,
    clock: Arc<dyn Clock>,
    last_emit: Mutex<HashMap<(CameraId, String), Instant>>,
    /// Wall-clock time (from the injected `Clock`) of the last keyframe that
    /// passed the sampling throttle, per camera. Drives the post-decode,
    /// pre-inference `sample_interval` throttle. Uses the `Clock` — not a
    /// raw `Instant` — so the throttle is deterministically testable.
    last_processed: Mutex<HashMap<CameraId, Timestamp>>,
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
        sink: Arc<dyn DetectionSink>,
        gallery: Arc<dyn FaceGallery>,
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
            sink,
            gallery,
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
                        queue.flush(&self.sink).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
