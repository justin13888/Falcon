//! Analysis wiring (adr/0011-cpu-only-analysis.pkl): the one inference
//! scheduler over the tuned detector, and each camera's analyzer fed by its
//! substream, or by its main stream's keyframes when it has none.

mod tasks;
mod units;

use std::sync::Arc;

use falcon_core::{
    CameraConfig, CameraId, Clock, DetectionConfig, EventBus, HealthRegistry, HealthSignal,
    RecordingCursors, StillStore,
};
use falcon_db::Repositories;
use falcon_vision::{
    AnalysisMotion, AnalysisOutputs, BatchDetector, CameraAnalyzerConfig, CvError,
    DeferredWriteQueue, DeviceMotion, DeviceMotionConfig, FaceStack, InferenceScheduler,
    InferenceSchedulerConfig, MotionRegionConfig, PlateStack, SheddingConfig, TrackerConfig,
};
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

/// Access units buffered between a camera's stream and its analyzer: a few
/// seconds of a 15 fps substream. Ingest never waits on it.
const ANALYSIS_FEED_CAPACITY: usize = 64;

/// How often the analysis pipeline's deferred detection and face rows are
/// retried: the cadence of the other deferred-write queues.
const DEFERRED_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// The analysis queue's cause on the shared `cv:persistence` signal,
/// distinct from the motion-gate pump's `detection-writes` and the audio
/// analyzer's `audio-writes`, so one queue draining never recovers
/// another's episode.
pub(crate) const ANALYSIS_WRITES_CAUSE: &str = "analysis-writes";

/// The process-wide analysis state every camera's analyzer shares.
pub(crate) struct AnalysisRig {
    scheduler: Arc<InferenceScheduler>,
    outputs: AnalysisOutputs,
    health: Arc<HealthRegistry>,
    detection: DetectionConfig,
    faces: Option<FaceStack>,
    /// Cloned into every camera, which shares its pace among them (adr/0080).
    plates: Option<PlateStack>,
    deferred: Arc<DeferredWriteQueue>,
}

impl std::fmt::Debug for AnalysisRig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnalysisRig").finish_non_exhaustive()
    }
}

/// What [`AnalysisRig::new`] is built from beyond the detector.
pub(crate) struct AnalysisRigParts<'a> {
    pub(crate) detection: &'a DetectionConfig,
    pub(crate) repos: &'a Repositories,
    pub(crate) event_bus: &'a Arc<dyn EventBus>,
    pub(crate) clock: &'a Arc<dyn Clock>,
    pub(crate) health: &'a Arc<HealthRegistry>,
    pub(crate) persistence_health: &'a Arc<HealthSignal>,
    pub(crate) cursors: &'a RecordingCursors,
    pub(crate) faces: Option<FaceStack>,
    pub(crate) plates: Option<PlateStack>,
    /// Where still frames are kept (adr/0065).
    pub(crate) stills: Arc<dyn StillStore>,
}

/// Where a camera's analysis frames come from (adr/0011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnalysisSource {
    /// The camera is not analysed.
    None,
    /// Every access unit of the camera's substream.
    Substream,
    /// The main stream's keyframes, for a camera with no substream.
    MainKeyframes,
}

/// What a chain is analysed on. `analysed`: a rig is running and the camera
/// opted into detection. `substream`: the camera's substream ingest was
/// built.
pub(crate) fn analysis_source(analysed: bool, substream: bool) -> AnalysisSource {
    match (analysed, substream) {
        (false, _) => AnalysisSource::None,
        (true, true) => AnalysisSource::Substream,
        (true, false) => AnalysisSource::MainKeyframes,
    }
}

/// The tracker's thresholds for a detection configuration: a track is born
/// at `confidence_threshold`, reported once its median score reaches it
/// (adr/0059), and kept alive by detections down to the tracker's low
/// threshold.
pub(crate) fn tracker_config(detection: &DetectionConfig) -> TrackerConfig {
    let defaults = TrackerConfig::default();
    TrackerConfig {
        high_confidence: detection.confidence_threshold,
        low_confidence: defaults.low_confidence.min(detection.confidence_threshold),
        ..defaults
    }
}

impl AnalysisRig {
    /// Start the inference pool over `detector`.
    ///
    /// # Errors
    ///
    /// [`CvError::Io`] when the pool's thread cannot be spawned.
    pub(crate) fn new(
        detector: Arc<dyn BatchDetector>,
        parts: AnalysisRigParts<'_>,
    ) -> Result<Self, CvError> {
        let scheduler = Arc::new(InferenceScheduler::start(
            detector,
            InferenceSchedulerConfig {
                max_batch: parts.detection.max_batch as usize,
                workers: 1,
            },
        )?);
        let deferred = Arc::new(DeferredWriteQueue::new(
            parts.detection.write_retry_capacity as usize,
            parts.detection.write_retry_max_age,
            parts.clock.clone(),
            parts.persistence_health.clone(),
            ANALYSIS_WRITES_CAUSE,
        ));
        Ok(Self {
            scheduler,
            outputs: AnalysisOutputs {
                sink: Arc::new(parts.repos.clone()),
                // Each item written is published, for the alert engine
                // and the event stream (adr/0072).
                reviews: Arc::new(falcon_alerts::PublishingReviewSink::new(
                    Arc::new(parts.repos.clone()),
                    parts.event_bus.clone(),
                )),
                gallery: Arc::new(parts.repos.clone()),
                event_bus: parts.event_bus.clone(),
                clock: parts.clock.clone(),
                cursors: Some(parts.cursors.clone()),
                deferred: Some(deferred.clone()),
                stills: Some(parts.stills),
            },
            health: parts.health.clone(),
            detection: parts.detection.clone(),
            faces: parts.faces,
            plates: parts.plates,
            deferred,
        })
    }

    /// The task retrying the detection and face rows every camera's
    /// analyzer deferred during a database outage, until `cancel` fires.
    pub(crate) fn deferred_flusher(&self, cancel: CancellationToken) -> BoxFuture<'static, ()> {
        Box::pin(self.deferred.clone().run_flusher(
            self.outputs.sink.clone(),
            DEFERRED_FLUSH_INTERVAL,
            cancel,
        ))
    }

    /// Drop a removed camera's queued inference.
    pub(crate) fn forget(&self, camera: CameraId) {
        self.scheduler.forget(camera);
    }

    /// The analyzer configuration for one camera, following `device` when
    /// its motion source reads the camera's own detector (adr/0035).
    pub(crate) fn analyzer_config(
        &self,
        cfg: &CameraConfig,
        device: Option<Arc<DeviceMotion>>,
    ) -> CameraAnalyzerConfig {
        CameraAnalyzerConfig {
            analysis_fps: self.detection.analysis_fps,
            shedding: SheddingConfig {
                min_fps: self.detection.analysis_fps_floor,
                lag_threshold: self.detection.analysis_lag_threshold,
                ..SheddingConfig::default()
            },
            regions: MotionRegionConfig {
                luma_threshold: cfg.motion_luma_threshold,
                frame_height: self.detection.motion_frame_height,
                normalize_contrast: self.detection.motion_contrast_normalization,
                calibration: self.detection.motion_calibration,
                lightswitch_fraction: self.detection.motion_lightswitch_fraction,
                static_time: self.detection.motion_static_time,
                min_frames: self.detection.motion_min_frames,
                max_regions: self.detection.max_regions_per_frame as usize,
                ..MotionRegionConfig::default()
            },
            tracker: tracker_config(&self.detection),
            event_debounce: self.detection.event_debounce,
            faces: self.faces.clone().filter(|_| cfg.face_enabled),
            plates: self.plates.clone(),
            decode_failure_threshold: self.detection.decode_failure_threshold,
            motion: AnalysisMotion::new(cfg.motion_source, device),
            masks: cfg.masks.clone(),
            zones: cfg.zones.clone(),
            review_gap: self.detection.review_gap,
        }
    }
}

/// The cause a restarted camera analyzer degrades `cv:camera:{id}` under,
/// distinct from the analyzer's own decode and codec causes.
pub(crate) const ANALYZER_RESTART_CAUSE: &str = "analyzer-restart";

/// A camera-chain task as the factory its supervision makes it with
/// (adr/0054).
pub(crate) type ChainTask = Box<dyn FnMut() -> Option<BoxFuture<'static, ()>> + Send>;

/// The device-motion state an analysed camera's analyzer follows, for its
/// ONVIF event driver to deliver into (adr/0035); `None` when its motion
/// source is luma or it has no event subscription.
pub(crate) fn device_motion(cfg: &CameraConfig) -> Option<Arc<DeviceMotion>> {
    (cfg.motion_source.uses_onvif() && cfg.onvif_events).then(|| {
        Arc::new(DeviceMotion::new(
            cfg.id,
            DeviceMotionConfig {
                hold: std::time::Duration::from_secs_f64(cfg.onvif_motion_hold_seconds),
                max_alarm: (cfg.onvif_max_alarm_seconds > 0.0)
                    .then(|| std::time::Duration::from_secs_f64(cfg.onvif_max_alarm_seconds)),
            },
        ))
    })
}

/// A rig over `detector` with the default detection configuration, for
/// tests that run real analyzers.
#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) fn test_rig(
    detector: Arc<dyn BatchDetector>,
    infra: &testkit::TestInfra,
) -> AnalysisRig {
    let clock: Arc<dyn Clock> = falcon_core::WallClock::shared();
    let health = HealthRegistry::new(infra.bus.clone());
    let persistence = health.component("cv:persistence");
    AnalysisRig::new(
        detector,
        AnalysisRigParts {
            detection: &DetectionConfig::default(),
            repos: &infra.repos,
            event_bus: &infra.bus,
            clock: &clock,
            health: &health,
            persistence_health: &persistence,
            cursors: &RecordingCursors::new(),
            faces: None,
            plates: None,
            stills: Arc::new(crate::stills::MediaStills::new(
                infra.media.clone(),
                infra.repos.stills.clone(),
            )),
        },
    )
    .expect("start the inference pool")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod shedding_tests;
