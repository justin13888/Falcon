//! Analysis wiring (adr/0011-cpu-only-analysis.pkl): the one inference
//! scheduler over the tuned detector, and each camera's analyzer fed by its
//! substream, or by its main stream's keyframes when it has none.

use std::sync::Arc;

use falcon_core::{
    CameraConfig, CameraId, CameraMeter, Clock, DetectionConfig, EventBus, HealthRegistry,
    HealthSignal, RecordingCursors,
};
use falcon_db::Repositories;
use falcon_ingest::{
    CameraIngest, KeyframeNotice, KeyframeStream, SubstreamBackoff, run_substream,
    with_parameter_sets,
};
use falcon_media::{FrameKind, MediaFrame, VideoCodec};
use falcon_vision::{
    AnalysisAccessUnit, AnalysisFeed, AnalysisMotion, AnalysisOutputs, BatchDetector,
    CameraAnalyzer, CameraAnalyzerConfig, CvError, DeferredWriteQueue, DeviceMotion,
    DeviceMotionConfig, FaceStack, InferenceScheduler, InferenceSchedulerConfig, KeyframeCodec,
    MotionRegionConfig, SheddingConfig, TrackerConfig,
};
use futures::StreamExt as _;
use futures::future::BoxFuture;
use tokio_util::sync::CancellationToken;

/// Access units buffered between a camera's stream and its analyzer: a few
/// seconds of a 15 fps substream. Ingest never waits on it.
const ANALYSIS_FEED_CAPACITY: usize = 64;

/// Face attempts per tracked person before giving up on it.
const MAX_FACE_ATTEMPTS: u32 = 5;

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

/// How one camera chain is wired for analysis and the motion-gate pump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChainAnalysis {
    pub(crate) source: AnalysisSource,
    /// Whether the chain tees its main-stream keyframes into a
    /// `KeyframeBroadcaster`: for main-keyframe analysis, for the
    /// motion-gate pump, or both.
    pub(crate) broadcaster: bool,
}

/// Plan a chain's analysis. `analysed`: a rig is running and the camera
/// opted into detection. `substream`: the camera's substream ingest was
/// built. `motion_pump`: the camera gates recording on motion and the
/// decode pump runs.
pub(crate) fn chain_analysis(analysed: bool, substream: bool, motion_pump: bool) -> ChainAnalysis {
    let source = match (analysed, substream) {
        (false, _) => AnalysisSource::None,
        (true, true) => AnalysisSource::Substream,
        (true, false) => AnalysisSource::MainKeyframes,
    };
    ChainAnalysis {
        source,
        broadcaster: motion_pump || source == AnalysisSource::MainKeyframes,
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
                // and the event stream (adr/0043).
                reviews: Arc::new(falcon_alerts::PublishingReviewSink::new(
                    Arc::new(parts.repos.clone()),
                    parts.event_bus.clone(),
                )),
                gallery: Arc::new(parts.repos.clone()),
                event_bus: parts.event_bus.clone(),
                clock: parts.clock.clone(),
                cursors: Some(parts.cursors.clone()),
                deferred: Some(deferred.clone()),
            },
            health: parts.health.clone(),
            detection: parts.detection.clone(),
            faces: parts.faces,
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
            max_face_attempts: MAX_FACE_ATTEMPTS,
            decode_failure_threshold: self.detection.decode_failure_threshold,
            motion: AnalysisMotion::new(cfg.motion_source, device),
            masks: cfg.masks.clone(),
            zones: cfg.zones.clone(),
            review_gap: self.detection.review_gap,
        }
    }

    /// The tasks analysing `cfg`, each named for supervision and given as
    /// the factory supervision makes it with: the analyzer, and the task
    /// feeding it, from the substream when the camera has one and from the
    /// main stream's `keyframes` otherwise. Empty when the camera opted out
    /// of detection. `device` is the camera's [`device_motion`], which its
    /// ONVIF event driver delivers into; `meter` is told of its analysis
    /// (adr/0060).
    pub(crate) fn camera_tasks(
        &self,
        cfg: &CameraConfig,
        substream: Option<Arc<dyn CameraIngest>>,
        keyframes: Option<KeyframeStream>,
        device: Option<Arc<DeviceMotion>>,
        meter: &Arc<CameraMeter>,
        cancel: &CancellationToken,
    ) -> Vec<(&'static str, ChainTask)> {
        if !cfg.detection_enabled {
            return Vec::new();
        }
        // The analysis channel exists once per chain. Its feed and its
        // receiver sit behind locks so a feed or an analyzer made again
        // after one died sends and reads on where the last one stopped,
        // as the process-wide scheduler and audio analyzer do.
        let (feed, rx) = AnalysisFeed::channel(cfg.id, ANALYSIS_FEED_CAPACITY);
        let feed = Arc::new(parking_lot::Mutex::new(feed));
        let feed_task: (&'static str, ChainTask) = match (substream, keyframes) {
            (Some(ingest), _) => {
                let cancel = cancel.clone();
                (
                    "analysis-substream",
                    Box::new(move || {
                        let feed = feed.clone();
                        Some(Box::pin(run_substream(
                            ingest.clone(),
                            SubstreamBackoff::default(),
                            cancel.clone(),
                            move |frame| {
                                if let Some(unit) = unit_from_frame(frame) {
                                    feed.lock().push(unit);
                                }
                            },
                        )) as BoxFuture<'static, ()>)
                    }),
                )
            }
            (None, Some(keyframes)) => {
                let cancel = cancel.clone();
                let keyframes = Arc::new(tokio::sync::Mutex::new(keyframes));
                (
                    "analysis-keyframes",
                    Box::new(move || {
                        let (feed, keyframes) = (feed.clone(), keyframes.clone());
                        let cancel = cancel.clone();
                        Some(Box::pin(async move {
                            let mut keyframes = keyframes.lock_owned().await;
                            loop {
                                tokio::select! {
                                    () = cancel.cancelled() => break,
                                    notice = keyframes.next() => match notice {
                                        Some(n) => {
                                            feed.lock().push(unit_from_keyframe(&n));
                                        }
                                        None => break,
                                    },
                                }
                            }
                        }) as BoxFuture<'static, ()>)
                    }),
                )
            }
            // Nothing to analyse: an analyzer with no feed would end at
            // once and be made again for ever.
            (None, None) => return Vec::new(),
        };
        let config = self.analyzer_config(cfg, device);
        let analyzer = self.restartable_analyzer(cfg.id, config, rx, meter, cancel);
        vec![("camera-analyzer", analyzer), feed_task]
    }

    /// The camera's analyzer as a factory that makes a fresh analyzer over
    /// the shared `rx` each time supervision asks (#31, adr/0054). Every
    /// analyzer after the first degrades `cv:camera:{id}` under
    /// [`ANALYZER_RESTART_CAUSE`] until it has run [`falcon_core::RESTART_MAX`]
    /// without ending; a new analyzer closes the review items the dead one
    /// left open before writing its own.
    fn restartable_analyzer(
        &self,
        camera: CameraId,
        config: CameraAnalyzerConfig,
        rx: tokio::sync::mpsc::Receiver<AnalysisAccessUnit>,
        meter: &Arc<CameraMeter>,
        cancel: &CancellationToken,
    ) -> ChainTask {
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let signal = self.health.component(format!("cv:camera:{camera}"));
        let (scheduler, outputs, health) = (
            self.scheduler.clone(),
            self.outputs.clone(),
            self.health.clone(),
        );
        let (meter, cancel) = (meter.clone(), cancel.clone());
        let mut made = false;
        Box::new(move || {
            let restarted = std::mem::replace(&mut made, true);
            if restarted {
                signal.degrade_cause(
                    ANALYZER_RESTART_CAUSE,
                    "camera analyzer ended unexpectedly and was restarted",
                );
            }
            let analyzer = CameraAnalyzer::new(
                camera,
                config.clone(),
                scheduler.clone(),
                outputs.clone(),
                &health,
            )
            .with_meter(meter.clone());
            let (rx, cancel, signal) = (rx.clone(), cancel.clone(), signal.clone());
            Some(Box::pin(async move {
                let mut rx = rx.lock_owned().await;
                let run = analyzer.run(&mut rx, cancel);
                tokio::pin!(run);
                if restarted {
                    let stable = tokio::select! {
                        () = &mut run => false,
                        () = tokio::time::sleep(falcon_core::RESTART_MAX) => true,
                    };
                    signal.recover_cause(
                        ANALYZER_RESTART_CAUSE,
                        "restarted camera analyzer ran stably or stopped",
                    );
                    if !stable {
                        return;
                    }
                }
                run.await;
            }))
        })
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

fn codec(codec: VideoCodec) -> KeyframeCodec {
    // Exhaustive: a new stream codec fails to compile here rather than
    // reaching the analyzer mislabelled.
    match codec {
        VideoCodec::H264 => KeyframeCodec::H264,
        VideoCodec::H265 => KeyframeCodec::H265,
    }
}

/// A substream video frame as an analysis access unit.
pub(crate) fn unit_from_frame(frame: MediaFrame) -> Option<AnalysisAccessUnit> {
    let FrameKind::Video(video) = frame.kind else {
        return None;
    };
    Some(AnalysisAccessUnit {
        codec: codec(video),
        payload: frame.payload,
        pts: frame.pts,
        keyframe: frame.is_keyframe,
        received_at: frame.received_at,
    })
}

/// A main-stream keyframe as an analysis access unit, its parameter sets
/// in-band so the analyzer's decoder can start on it.
pub(crate) fn unit_from_keyframe(notice: &KeyframeNotice) -> AnalysisAccessUnit {
    AnalysisAccessUnit {
        codec: codec(notice.codec),
        payload: with_parameter_sets(&notice.params, &notice.payload),
        pts: notice.pts,
        keyframe: true,
        received_at: notice.received_at,
    }
}

/// A rig over `detector` with the default detection configuration, for
/// tests that run real analyzers.
#[cfg(test)]
#[allow(clippy::expect_used)]
pub(crate) fn test_rig(
    detector: Arc<dyn BatchDetector>,
    repos: &Repositories,
    event_bus: &Arc<dyn EventBus>,
) -> AnalysisRig {
    let clock: Arc<dyn Clock> = falcon_core::WallClock::shared();
    let health = HealthRegistry::new(event_bus.clone());
    let persistence = health.component("cv:persistence");
    AnalysisRig::new(
        detector,
        AnalysisRigParts {
            detection: &DetectionConfig::default(),
            repos,
            event_bus,
            clock: &clock,
            health: &health,
            persistence_health: &persistence,
            cursors: &RecordingCursors::new(),
            faces: None,
        },
    )
    .expect("start the inference pool")
}

#[cfg(test)]
mod tests;

/// Rate shedding against the recording it must not touch (adr/0062).
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod shedding_tests {
    use std::time::{Duration, Instant};

    use bytes::Bytes;
    use falcon_ingest::{FrameStream, SyntheticCameraIngest};
    use falcon_media::ConcatSegmentMuxer;
    use falcon_record::{Recorder, RecorderConfig};
    use jiff::Timestamp;

    use super::*;

    /// A real 64x64 H.264 keyframe, parameter sets in-band.
    const KEYFRAME: &[u8] =
        include_bytes!("../../../falcon-vision/tests/fixtures/keyframe_64x64.h264");
    const DELAY: Duration = Duration::from_secs(1);

    /// Takes [`DELAY`] over every batch.
    struct SlowDetector;

    impl BatchDetector for SlowDetector {
        fn detect_batch(
            &self,
            crops: &[image::RgbImage],
        ) -> Result<Vec<Vec<falcon_vision::Detection>>, CvError> {
            std::thread::sleep(DELAY);
            Ok(vec![Vec::new(); crops.len()])
        }
        fn input_size(&self) -> u32 {
            64
        }
        fn name(&self) -> &'static str {
            "slow"
        }
    }

    #[tokio::test]
    async fn the_settings_reach_the_analyzer() {
        let infra = testkit::TestInfra::new().await.unwrap();
        let mut rig = test_rig(Arc::new(SlowDetector), &infra.repos, &infra.bus);
        let cfg = testkit::synthetic_camera_config(CameraId::new());
        // The settings' defaults are the analyzer's own.
        assert_eq!(
            format!("{:?}", rig.analyzer_config(&cfg, None).shedding),
            format!("{:?}", SheddingConfig::default())
        );
        rig.detection.analysis_fps_floor = 2.5;
        rig.detection.analysis_lag_threshold = Duration::from_millis(700);
        let shedding = rig.analyzer_config(&cfg, None).shedding;
        assert!((shedding.min_fps - 2.5).abs() < f32::EPSILON);
        assert_eq!(shedding.lag_threshold, Duration::from_millis(700));
    }

    /// One stream feeds the recorder and, through the analysis feed, an
    /// analyzer whose detector is far too slow. The analyzer sheds; the
    /// recording holds the whole stream, end to end, and the stream never
    /// waited for analysis.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_detector_leaves_no_gap_in_the_recording() {
        let infra = testkit::TestInfra::with_capacity(1024).await.unwrap();
        let camera = infra.insert_camera("busy").await.unwrap();
        let rig = test_rig(Arc::new(SlowDetector), &infra.repos, &infra.bus);
        let mut cfg = testkit::synthetic_camera_config(camera);
        cfg.onvif_url = Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap());
        cfg.onvif_events = true;
        cfg.motion_source = falcon_core::MotionSource::Onvif;
        // The device reports motion throughout, so every sampled frame is
        // inferred.
        let device = device_motion(&cfg).unwrap();
        device.record_at(true, Instant::now());
        let mut config = rig.analyzer_config(&cfg, Some(device));
        config.shedding.lag_threshold = Duration::from_millis(200);
        config.shedding.window = Duration::from_millis(500);

        let stats = falcon_core::CameraStats::new();
        let meter = stats.track(camera);
        let cancel = CancellationToken::new();
        let (mut feed, rx) = AnalysisFeed::channel(camera, ANALYSIS_FEED_CAPACITY);
        let mut analyzer = rig.restartable_analyzer(camera, config, rx, &meter, &cancel);
        let analyzer = tokio::spawn(analyzer().unwrap());
        let signal = rig.health.component(format!("cv:camera:{camera}"));

        let recorder = Recorder::new(
            RecorderConfig {
                target_segment_duration: Duration::from_millis(200),
                max_segment_duration: Duration::from_secs(2),
                chunk_duration: Duration::from_secs(1),
                ..RecorderConfig::defaults_for_camera(camera)
            },
            infra.media.clone(),
            Arc::new(ConcatSegmentMuxer),
            Arc::new(falcon_media::AlwaysRecord),
            infra.repos.segments.clone(),
            infra.repos.chunks.clone(),
            infra.repos.recordings.clone(),
            infra.bus.clone(),
        )
        .with_meter(meter.clone());
        let (params, _) = SyntheticCameraIngest::new(camera).start().await.unwrap();
        let (tx, mut frames) = tokio::sync::mpsc::channel(256);
        let frames: FrameStream =
            Box::pin(futures::stream::poll_fn(move |cx| frames.poll_recv(cx)));
        let recording =
            tokio::spawn(
                async move { recorder.run(params, frames, CancellationToken::new()).await },
            );

        // 50 fps, until the rate has been lowered and a second more.
        let started = Instant::now();
        let (mut last, mut longest_pause) = (Duration::ZERO, Duration::ZERO);
        let mut shed_at = None;
        while shed_at.is_none_or(|at: Duration| last < at + DELAY) {
            let pts = started.elapsed();
            assert!(pts < Duration::from_secs(30), "the rate was never lowered");
            longest_pause = longest_pause.max(pts.saturating_sub(last));
            last = pts;
            let frame = MediaFrame {
                payload: Bytes::from_static(KEYFRAME),
                kind: FrameKind::Video(VideoCodec::H264),
                pts,
                dts: pts,
                is_keyframe: true,
                received_at: Timestamp::now(),
            };
            tx.send(Ok(frame.clone())).await.unwrap();
            feed.push(unit_from_frame(frame).unwrap());
            if shed_at.is_none() && signal.is_degraded() {
                shed_at = Some(pts);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(tx);
        let recording = recording.await.unwrap().unwrap();
        cancel.cancel();
        analyzer.await.unwrap();

        assert!(
            longest_pause < DELAY / 2,
            "the stream waited {longest_pause:?} for analysis"
        );
        assert_eq!(
            stats.snapshot(camera).unwrap().gaps,
            falcon_core::GapSummary::default()
        );
        let mut segments = infra
            .repos
            .segments
            .list_for_recording(recording, u32::MAX, 0)
            .await
            .unwrap();
        segments.sort_by_key(|s| s.sequence);
        assert!(
            segments
                .iter()
                .enumerate()
                .all(|(i, s)| s.sequence == i as u64),
            "a segment is missing"
        );
        let recorded: f64 = segments.iter().map(|s| s.duration_seconds).sum();
        assert!(
            (recorded - last.as_secs_f64()).abs() < 0.2,
            "recorded {recorded} s of {last:?}"
        );
    }
}
