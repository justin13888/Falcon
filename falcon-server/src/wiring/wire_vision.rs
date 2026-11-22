//! Vision wiring: decode-backend selection, and the detection scheduler,
//! audio analyzer and face-matcher refresh tasks.

use std::sync::Arc;

use falcon_core::{
    Clock, DecodeBackend, EventBus, FalconConfig, GracefulShutdown, HealthRegistry, HealthSignal,
    RecordingCursors, spawn_supervised, spawn_supervised_unit,
};
use falcon_db::Repositories;
use falcon_vision::{
    AudioAnalyzer, AudioAnalyzerConfig, AudioClass, DecodeBackendSelection, DetectionScheduler,
    FaceDetector, FaceEmbedder, FaceMatcher, ObjectDetector, RuntimeNvdecProbe, SchedulerConfig,
    SchedulerKeyframe, StubObjectDetector, select_decode_backend,
};
use futures::StreamExt as _;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::wire_models::{AudioRig, analyzer_audio_frame};
use super::wire_motion::{CameraCleanupHooks, MotionGateDirectory};

/// Interval between periodic face-matcher index refreshes — the safety net for
/// out-of-band enrollment DB edits (direct SQL, backup restores) that bypass
/// the GraphQL mutations (cv/face.md Design, [server/wiring] matrix). The
/// mutation-triggered refresh keeps the common enroll/delete path fresh within
/// milliseconds; this bound caps staleness for everything else.
const FACE_MATCHER_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Capacity of the hand-off channel between the per-camera keyframe
/// forwarders and the CV scheduler. Deliberately small: the real buffering is
/// each camera's own broadcast ring ([stream/keyframes]), and a full channel
/// backpressures the forwarder so lag lands on the *lagging camera's* ring —
/// preserving per-camera loss accounting (`cv:keyframes:{id}`).
pub(super) const CV_KEYFRAME_QUEUE_CAPACITY: usize = 16;

/// What the analysis tasks share: the process-wide handles every CV
/// component is built against.
#[derive(Clone, Copy)]
pub(super) struct CvShared<'a> {
    pub(super) config: &'a FalconConfig,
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

/// Probe and select the keyframe decode backend, once, before any CV or
/// motion-gate construction.
pub(super) async fn select_decode(
    config: &FalconConfig,
    event_bus: &Arc<dyn EventBus>,
) -> eyre::Result<DecodeBackendSelection> {
    // 7a. Decode backend probe + selection ([server/wiring] step 7a,
    // [cv/pipeline] D6): resolve `decode.backend` once, before any CV or
    // motion-gate construction. `nvdec` aborts startup on a failed probe;
    // `auto` falls back to the CPU backend with a loud WARN and a standing
    // `cv:decode` degradation; `cpu` runs no probe. The probe may initialize
    // the CUDA driver — driver init can stall — so it runs on spawn_blocking.
    let requested_backend = config.decode.backend;
    let decode_selection = tokio::task::spawn_blocking(move || {
        select_decode_backend(requested_backend, &RuntimeNvdecProbe::default())
    })
    .await
    .map_err(|e| eyre::eyre!("decode backend probe task panicked: {e}"))?
    .map_err(|e| eyre::eyre!("{e}"))?;
    match &decode_selection.fallback_reason {
        Some(reason) => warn!(
            requested = requested_backend.as_str(),
            selected = decode_selection.backend,
            rejected = "nvdec",
            reason = %reason,
            "DECODE BACKEND FALLBACK: NVDEC is unavailable, CV keyframe decode runs on the CPU. \
             On a large camera set this is a performance cliff (~10-20% of a core per analyzed \
             camera vs ~1-2% on NVDEC; the ~50-camera target assumes NVDEC — \
             docs/operations/host-setup.md). The selection is fixed for the process lifetime \
             and cv:decode stays degraded until a restart with a working GPU."
        ),
        None => info!(
            requested = requested_backend.as_str(),
            backend = decode_selection.backend,
            "decode backend selected"
        ),
    }
    publish_decode_backend_health(requested_backend, &decode_selection, event_bus);
    Ok(decode_selection)
}

/// The detection scheduler's inputs beyond [`CvShared`].
pub(super) struct SchedulerParts {
    pub(super) cv_rx: Option<tokio::sync::mpsc::Receiver<SchedulerKeyframe>>,
    pub(super) object_detector: Option<Arc<dyn ObjectDetector>>,
    pub(super) face_detector: Option<Arc<dyn FaceDetector>>,
    pub(super) face_embedder: Option<Arc<dyn FaceEmbedder>>,
    pub(super) scheduler_face_matcher: Option<Arc<dyn FaceMatcher>>,
    pub(super) decode_selection: DecodeBackendSelection,
}

/// Start the `detection-scheduler` task when anything consumes decoded
/// keyframes (`cv_rx` is `Some`).
pub(super) fn spawn_detection_scheduler(
    parts: SchedulerParts,
    shared: &CvShared<'_>,
) -> Option<JoinHandle<()>> {
    let SchedulerParts {
        cv_rx,
        object_detector,
        face_detector,
        face_embedder,
        scheduler_face_matcher,
        decode_selection,
    } = parts;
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
    // CV scheduler — consumes keyframes from the registry's forwarder
    // channel, decodes every one exactly once, feeds the decoded image to
    // the motion gates unconditionally, and only then lets
    // `detection.interval` throttle inference (decode-then-throttle,
    // [stream/keyframes] "Two consumers"). Spawned when object detection,
    // face recognition, or per-camera motion gating needs decoded keyframes
    // ([server/wiring] matrix): only with all three off is no camera teed
    // and the scheduler never started. When detection is off, object
    // detection is an inert `StubObjectDetector` so the same scheduler still
    // drives the face stack and/or the motion-gate decode pump.
    if let Some(mut cv_rx) = cv_rx {
        let detector = object_detector.unwrap_or_else(|| {
            Arc::new(StubObjectDetector::new(vec![])) as Arc<dyn ObjectDetector>
        });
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
            "detection-writes",
        ));
        let scheduler = Arc::new(
            DetectionScheduler::new(
                SchedulerConfig {
                    sample_interval: config.detection.interval,
                    event_debounce: config.detection.event_debounce,
                    min_confidence: config.detection.confidence_threshold,
                    face_enabled: config.face.enabled,
                    max_faces_per_frame: 8,
                    decode_failure_threshold: config.detection.decode_failure_threshold,
                },
                // The decoder the step-7a backend selection produced —
                // NVDEC or CPU, never re-decided here ([server/wiring]
                // matrix, Keyframe decoder row).
                decode_selection.decoder.clone(),
                detector,
                face_detector,
                face_embedder,
                scheduler_face_matcher,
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
        // scheduler task never exits early and trips process shutdown.
        let cv_cancel = shutdown.child_token();
        Some(spawn_supervised(
            "detection-scheduler",
            shutdown.clone(),
            async move {
                let stream = futures::stream::poll_fn(move |cx| cv_rx.poll_recv(cx))
                    .chain(futures::stream::pending());
                tokio::pin!(stream);
                scheduler_for_task.run(&mut stream, cv_cancel).await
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
            "audio-writes",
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
        spawn_supervised("audio-analyzer", shutdown.clone(), async move {
            // Holding a sender clone keeps the channel open across camera
            // rebuilds (mirroring the CV keyframe channel): the supervised
            // task must never exit early because the camera set is
            // momentarily empty.
            let _keep_open = frames_tx;
            let mut frames_rx = frames_rx;
            let stream = futures::stream::poll_fn(move |cx| frames_rx.poll_recv(cx))
                .filter_map(|n| futures::future::ready(analyzer_audio_frame(n)));
            tokio::pin!(stream);
            analyzer.run(&mut stream, audio_cancel).await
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
    spawn_supervised_unit("face-matcher-refresh", shutdown.clone(), async move {
        let mut interval = tokio::time::interval(FACE_MATCHER_REFRESH_INTERVAL);
        // Skip the immediate first tick: startup already refreshed once.
        interval.tick().await;
        loop {
            tokio::select! {
                () = refresh_cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Err(e) = refresh_matcher.refresh().await {
                        warn!(error = %e, "periodic face matcher refresh failed");
                    }
                }
            }
        }
    })
}

/// Publish the `cv:decode` health outcome of startup decode-backend
/// selection ([server/wiring] step 7a, [cv/pipeline] "Observability of
/// backend state", [core/event-bus] component table).
///
/// - An `auto` fallback **degrades** `cv:decode` with the probe-failure
///   reason as the detail. The degradation never recovers in-process:
///   selection runs once at startup, so it is a standing statement of
///   reduced decode capacity, cleared only by a restart on a fixed host.
/// - Any non-fallback outcome publishes an `Up` event naming the selected
///   backend, so the running backend is visible through `systemHealth`, the
///   `system_events` row, and MQTT — not just a boot log line.
pub(super) fn publish_decode_backend_health(
    requested: DecodeBackend,
    selection: &DecodeBackendSelection,
    bus: &Arc<dyn EventBus>,
) {
    match &selection.fallback_reason {
        Some(reason) => {
            falcon_core::HealthSignal::new("cv:decode", bus.clone()).degrade(format!(
                "decode backend fell back to {} ({}): {reason}; fixed until restart",
                selection.backend,
                requested.as_str(),
            ));
        }
        None => {
            bus.publish(falcon_core::Event::new(
                falcon_core::EventPayload::SystemHealth(falcon_core::SystemHealthEvent {
                    component: "cv:decode".to_owned(),
                    status: falcon_core::HealthStatus::Up,
                    detail: Some(format!(
                        "decode backend {} selected (decode.backend = {})",
                        selection.backend,
                        requested.as_str(),
                    )),
                }),
            ));
        }
    }
}
