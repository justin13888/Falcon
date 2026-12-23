//! Vision wiring: the keyframe decoder, and the detection scheduler, audio
//! analyzer and face-matcher refresh tasks.

use std::sync::Arc;

use falcon_core::{
    Clock, EventBus, GracefulShutdown, HealthRegistry, HealthSignal, RecordingCursors,
    RuntimeSettings, spawn_supervised,
};
use falcon_db::Repositories;
use falcon_vision::{
    AudioAnalyzer, AudioAnalyzerConfig, AudioClass, DetectionScheduler, FaceMatcher,
    KeyframeDecoder, ObjectDetector, OpenH264Decoder, SchedulerConfig, SchedulerKeyframe,
    StubObjectDetector, TimedDecoder,
};
use futures::StreamExt as _;
use tokio::task::JoinHandle;
use tracing::warn;

use super::wire_models::{AudioRig, analyzer_audio_frame};
use super::wire_motion::{CameraCleanupHooks, MotionGateDirectory};

/// Interval between periodic face-matcher index refreshes — the safety net for
/// out-of-band enrollment DB edits (direct SQL, backup restores) that bypass
/// the API's face writes (cv/face.md Design, [server/wiring] matrix). The
/// mutation-triggered refresh keeps the common enroll/delete path fresh within
/// milliseconds; this bound caps staleness for everything else.
const FACE_MATCHER_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Capacity of the hand-off channel between the per-camera keyframe
/// forwarders and the CV scheduler. Deliberately small: the real buffering is
/// each camera's own broadcast ring ([stream/keyframes]), and a full channel
/// backpressures the forwarder so lag lands on the *lagging camera's* ring —
/// preserving per-camera loss accounting (`cv:keyframes:{id}`).
pub(super) const CV_KEYFRAME_QUEUE_CAPACITY: usize = 16;

/// The motion-gate pump's and the audio analyzer's causes on the shared
/// `cv:persistence` signal.
pub(super) const PUMP_WRITES_CAUSE: &str = "detection-writes";
pub(super) const AUDIO_WRITES_CAUSE: &str = "audio-writes";

/// What the analysis tasks share: the process-wide handles every CV
/// component is built against.
#[derive(Clone, Copy)]
pub(super) struct CvShared<'a> {
    pub(super) config: &'a RuntimeSettings,
    pub(super) repos: &'a Repositories,
    pub(super) event_bus: &'a Arc<dyn EventBus>,
    pub(super) clock: &'a Arc<dyn Clock>,
    pub(super) shutdown: &'a GracefulShutdown,
    pub(super) cv_health: &'a Arc<HealthRegistry>,
    pub(super) cv_persistence_health: &'a Arc<HealthSignal>,
    pub(super) motion_gates: &'a Arc<MotionGateDirectory>,
    pub(super) recording_cursors: &'a RecordingCursors,
    pub(super) cv_cleanup: &'a Arc<CameraCleanupHooks>,
}

/// The keyframe decoder every CV consumer shares: the CPU OpenH264 backend
/// wrapped in [`TimedDecoder`] for `falcon_cv_decode_seconds`. There is no
/// hardware decode to select (adr/0013).
pub(super) fn keyframe_decoder() -> Arc<dyn KeyframeDecoder> {
    Arc::new(TimedDecoder::new(Arc::new(OpenH264Decoder::new())))
}

/// The motion-gate decode pump's inputs beyond [`CvShared`].
pub(super) struct SchedulerParts {
    pub(super) cv_rx: Option<tokio::sync::mpsc::Receiver<SchedulerKeyframe>>,
    pub(super) decoder: Arc<dyn KeyframeDecoder>,
}

/// Start the `detection-scheduler` task as the motion gates' decode pump
/// when any camera gates recording on motion (`cv_rx` is `Some`). Object
/// detection and faces run in the per-camera analyzers (adr/0011); this
/// scheduler runs an inert detector and no face stack.
pub(super) fn spawn_detection_scheduler(
    parts: SchedulerParts,
    shared: &CvShared<'_>,
) -> Option<JoinHandle<()>> {
    let SchedulerParts { cv_rx, decoder } = parts;
    let CvShared {
        config,
        repos,
        event_bus,
        clock,
        shutdown,
        cv_health,
        cv_persistence_health,
        motion_gates,
        recording_cursors,
        cv_cleanup,
    } = *shared;
    // Decode pump: consumes keyframes from the registry's forwarder
    // channel and decodes each exactly once for the motion gates
    // ([stream/keyframes] "Two consumers"). Spawned only when some camera
    // gates recording on motion; detection and faces never run here.
    if let Some(cv_rx) = cv_rx {
        let detector: Arc<dyn ObjectDetector> = Arc::new(StubObjectDetector::new(vec![]));
        // Deferred-write queue: detection/face rows whose insert fails
        // during a DB outage are retried best-effort within bounds; drops
        // are loud and degrade `cv:persistence` ([cv/pipeline] deferred
        // writes, [core/event-bus] component table).
        let deferred_queue = Arc::new(falcon_vision::DeferredWriteQueue::new(
            config.detection.write_retry_capacity as usize,
            config.detection.write_retry_max_age,
            clock.clone(),
            // The shared `cv:persistence` signal — the audio queue holds the
            // same instance under its own cause (core/event-bus.md).
            cv_persistence_health.clone(),
            PUMP_WRITES_CAUSE,
        ));
        let scheduler = Arc::new(
            DetectionScheduler::new(
                SchedulerConfig {
                    sample_interval: std::time::Duration::from_secs_f32(
                        1.0 / config.detection.analysis_fps,
                    ),
                    event_debounce: config.detection.event_debounce,
                    min_confidence: config.detection.confidence_threshold,
                    face_enabled: false,
                    max_faces_per_frame: 8,
                    decode_failure_threshold: config.detection.decode_failure_threshold,
                },
                // The one shared keyframe decoder ([server/wiring] matrix,
                // Keyframe decoder row).
                decoder,
                detector,
                None,
                None,
                None,
                // The vision ports' database adapter
                // (adr/0029-crate-topology.pkl).
                Arc::new(repos.clone()),
                Arc::new(repos.clone()),
                event_bus.clone(),
                clock.clone(),
            )
            .with_deferred_queue(deferred_queue)
            // Share the CV health registry so this scheduler and the audio
            // analyzer degrade the same `cv:camera:{id}` signal instances
            // (core/event-bus.md `HealthSignal`).
            .with_health_registry(cv_health.clone())
            // Decoded keyframes flow to the per-camera luma gates BEFORE the
            // sampling throttle ([stream/recording] D8).
            .with_motion_sink(motion_gates.clone())
            // Read-only view of the recorders' positions, so detection and
            // face events name the footage they came from
            // ([core/recording-cursor]). Read-only by construction: nothing
            // here can influence recording (architecture.md D4).
            .with_recording_cursors(recording_cursors.clone()),
        );
        // Camera removal drops the scheduler's per-camera state
        // ([cv/pipeline] camera removal).
        {
            let scheduler = scheduler.clone();
            cv_cleanup.register(move |camera_id| scheduler.forget_camera(camera_id));
        }
        let scheduler_for_task = scheduler.clone();
        // Consume the registry's keyframe channel. The registry holds the
        // sender for the process lifetime, and the chained `pending()` keeps
        // the stream alive even if every sender drops, so the supervised
        // scheduler task never exits early. The receiver sits behind a lock
        // so a restarted scheduler reads on where the last one stopped.
        let cv_cancel = shutdown.child_token();
        let cv_rx = Arc::new(tokio::sync::Mutex::new(cv_rx));
        Some(spawn_supervised(
            "detection-scheduler",
            shutdown.clone(),
            move || {
                let (scheduler, cv_rx) = (scheduler_for_task.clone(), cv_rx.clone());
                let cancel = cv_cancel.clone();
                async move {
                    let mut cv_rx = cv_rx.lock_owned().await;
                    let stream = futures::stream::poll_fn(move |cx| cv_rx.poll_recv(cx))
                        .chain(futures::stream::pending());
                    tokio::pin!(stream);
                    scheduler.run(&mut stream, cancel).await
                }
            },
        ))
    } else {
        None
    }
}

/// Start the `audio-analyzer` task when `audio.enabled` built a rig.
pub(super) fn spawn_audio_analyzer(
    audio_rig: Option<AudioRig>,
    shared: &CvShared<'_>,
) -> Option<JoinHandle<()>> {
    let CvShared {
        config,
        repos,
        event_bus,
        clock,
        shutdown,
        cv_health,
        cv_persistence_health,
        motion_gates,
        recording_cursors,
        cv_cleanup,
    } = *shared;
    // Audio analyzer ([cv/audio], [server/wiring] task inventory): one
    // supervised consumer over the per-camera audio tees. Spawned iff
    // `audio.enabled` produced a rig above — with audio off there is no
    // task, no bus publisher, and no `audio_events` writer at all. Failed
    // row inserts ride the same deferred-write posture (and the same
    // `cv:persistence` component) as detection rows; the recording trigger
    // is the one-way `MotionGateDirectory::force_open` signal, wired only
    // when `audio.trigger_recording`.
    audio_rig.map(|rig| {
        let AudioRig {
            classifier,
            frames_tx,
            frames_rx,
        } = rig;
        let audio_deferred = Arc::new(falcon_vision::DeferredWriteQueue::new(
            config.detection.write_retry_capacity as usize,
            config.detection.write_retry_max_age,
            clock.clone(),
            // Same `cv:persistence` instance as the CV queue, own cause
            // (core/event-bus.md `HealthSignal`).
            cv_persistence_health.clone(),
            AUDIO_WRITES_CAUSE,
        ));
        let mut analyzer = AudioAnalyzer::new(
            AudioAnalyzerConfig {
                confidence_threshold: config.audio.confidence_threshold,
                event_debounce: config.audio.event_debounce,
                trigger_classes: config
                    .audio
                    .trigger_classes
                    .iter()
                    .filter_map(|s| AudioClass::parse(s))
                    .collect(),
                trigger_cooldown: config.audio.trigger_cooldown,
                // The one decode-failure knob governs both keyframe and
                // audio decode health ([cv/audio] "Health").
                decode_failure_threshold: config.detection.decode_failure_threshold,
            },
            classifier,
            Arc::new(repos.clone()),
            event_bus.clone(),
            clock.clone(),
        )
        .with_deferred_queue(audio_deferred)
        // Shared with the scheduler: one `cv:camera:{id}` signal per camera
        // across both writers (core/event-bus.md `HealthSignal`).
        .with_health_registry(cv_health.clone())
        // Same read-only recording positions the scheduler uses, so audio
        // events link to footage identically ([core/recording-cursor]).
        .with_recording_cursors(recording_cursors.clone());
        if config.audio.trigger_recording {
            analyzer = analyzer.with_trigger(motion_gates.clone());
        }
        let analyzer = Arc::new(analyzer);
        // Camera removal drops the analyzer's per-camera state
        // ([cv/pipeline] camera removal).
        {
            let analyzer = analyzer.clone();
            cv_cleanup.register(move |camera_id| analyzer.forget_camera(camera_id));
        }
        let audio_cancel = shutdown.child_token();
        // The receiver sits behind a lock so a restarted analyzer reads on
        // where the last one stopped.
        let frames_rx = Arc::new(tokio::sync::Mutex::new(frames_rx));
        spawn_supervised("audio-analyzer", shutdown.clone(), move || {
            // Holding a sender clone keeps the channel open across camera
            // rebuilds (mirroring the CV keyframe channel): the supervised
            // task must never exit early because the camera set is
            // momentarily empty.
            let keep_open = frames_tx.clone();
            let (analyzer, frames_rx) = (analyzer.clone(), frames_rx.clone());
            let cancel = audio_cancel.clone();
            async move {
                let _keep_open = keep_open;
                let mut frames_rx = frames_rx.lock_owned().await;
                let stream = futures::stream::poll_fn(move |cx| frames_rx.poll_recv(cx))
                    .filter_map(|n| futures::future::ready(analyzer_audio_frame(n)));
                tokio::pin!(stream);
                analyzer.run(&mut stream, cancel).await
            }
        })
    })
}

/// Drop a removed camera's shared `cv:camera:{id}` signal. Registered after
/// the scheduler's and analyzer's own hooks.
pub(super) fn register_health_cleanup(
    cv_health: &Arc<HealthRegistry>,
    cv_cleanup: &Arc<CameraCleanupHooks>,
) {
    // Registered LAST, after the scheduler's and analyzer's own forget
    // hooks: once every writer has recovered its causes for the removed
    // camera, drop the shared `cv:camera:{id}` registry entry so a re-added
    // camera starts from a fresh, healthy signal (core/event-bus.md).
    {
        let cv_health = cv_health.clone();
        cv_cleanup.register(move |camera_id| {
            cv_health.forget(&format!("cv:camera:{camera_id}"));
        });
    }
}

/// Start the `face-matcher-refresh` safety-net task.
pub(super) fn spawn_face_refresh(
    face_matcher: &Arc<dyn FaceMatcher>,
    shutdown: &GracefulShutdown,
) -> JoinHandle<()> {
    // Face matcher periodic refresh: a supervised safety-net task that
    // reconciles the in-memory index with out-of-band DB edits (direct SQL,
    // restores) that bypass the enrollFace/deleteFaceIdentity mutations. The
    // interval is pinned at 60s (cv/face.md Design). Child-token `select!` so it
    // unwinds promptly on shutdown; its handle joins the drain set.
    let refresh_matcher = face_matcher.clone();
    let refresh_cancel = shutdown.child_token();
    spawn_supervised("face-matcher-refresh", shutdown.clone(), move || {
        let (matcher, cancel) = (refresh_matcher.clone(), refresh_cancel.clone());
        async move {
            let mut interval = tokio::time::interval(FACE_MATCHER_REFRESH_INTERVAL);
            // Skip the immediate first tick: startup already refreshed once.
            interval.tick().await;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        if let Err(e) = matcher.refresh().await {
                            warn!(error = %e, "periodic face matcher refresh failed");
                        }
                    }
                }
            }
        }
    })
}
