//! Runtime camera registry ([server/wiring](../../docs/server/wiring.md)
//! "Runtime camera lifecycle"): the live map from `camera_id` to that
//! camera's supervised chain (child cancellation token, task join handles,
//! HLS assembler registration, keyframe broadcaster + CV feed when teed).
//!
//! Boot populates it — once per configured camera, then once per DB-only
//! camera row created through GraphQL in an earlier run — and afterwards it
//! is the **single mutation point**: the GraphQL camera mutations reach it
//! through the [`falcon_api::CameraLifecycle`] handle in `GraphQLContext`
//! and start, rebuild, or tear down chains while the process keeps running.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use falcon_api::{CameraLifecycle, CameraLifecycleError};
use falcon_core::{
    CameraConfig, CameraId, Clock, EventBus, GracefulShutdown, HealthSignal, IngestConfig,
    RtspTransport, await_with_timeout,
};
use falcon_cv::SchedulerKeyframe;
use falcon_db::Repositories;
use falcon_storage::Storage;
use falcon_stream::{
    CameraSupervisor, HlsAssembler, HlsRegistry, KeyframeBroadcaster, Mp4SegmentMuxer, Recorder,
    RecorderConfig, SupervisorConfig,
};
use futures::StreamExt as _;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, error, info, warn};
use url::Url;

use crate::wiring::{MotionGateDirectory, WiringError, build_camera_ingest, select_motion_gate};

/// Per-camera keyframe ring capacity ([stream/keyframes] Design): at one
/// keyframe every ~2s this is minutes of backlog before a lagging CV
/// consumer starts losing that camera's keyframes (counted + degraded via
/// `cv:keyframes:{id}` — never silent).
pub(crate) const KEYFRAME_RING_CAPACITY: usize = 128;

/// HLS live window size in segments ([stream/hls] Design).
const HLS_WINDOW_SEGMENTS: usize = 12;

/// Bounded deadline when awaiting a removed / rebuilt camera's chain — the
/// same figure as the process-wide shutdown drain ([core/shutdown],
/// server/wiring.md runtime lifecycle).
const CHAIN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Pinned settings for a camera that exists only as a DB row (created through
/// `addCamera`, which carries just name/url/transport). Config-declared
/// cameras never use these — the config file is their source of truth.
///
/// - segment duration 2 s (the testkit/dev default),
/// - `retention_days = 0` (keep forever — a runtime camera is never silently
///   deleted; declare it in config to opt into retention),
/// - motion gating off (always record — the safe default),
/// - detection and face opted **in** (still gated on the global
///   `detection.enabled` / `face.enabled` switches).
pub(crate) const RUNTIME_CAMERA_SEGMENT_DURATION_SECONDS: f32 = 2.0;

/// Build the [`CameraConfig`] a DB-only camera row runs with (see
/// [`RUNTIME_CAMERA_SEGMENT_DURATION_SECONDS`] for the pinned defaults).
pub(crate) fn camera_config_from_row(row: &falcon_db::Camera) -> Result<CameraConfig, WiringError> {
    let url = Url::parse(&row.url).map_err(|e| WiringError::InvalidCameraUrl {
        url: row.url.clone(),
        reason: e.to_string(),
    })?;
    Ok(CameraConfig {
        id: row.id,
        name: row.name.clone(),
        url,
        username: None,
        password_env: None,
        transport: match row.transport.as_str() {
            "udp" => RtspTransport::Udp,
            _ => RtspTransport::Tcp,
        },
        segment_duration_seconds: RUNTIME_CAMERA_SEGMENT_DURATION_SECONDS,
        retention_days: 0,
        motion_gating: false,
        motion_sensitivity: 0.02,
        motion_luma_threshold: 12,
        motion_cooldown_seconds: 10.0,
        // `addCamera` carries no zones: a runtime camera runs zoneless (the
        // implicit whole-frame zone — moot while `motion_gating` is pinned
        // off). Declare the camera in config to give it zones.
        zones: Vec::new(),
        detection_enabled: true,
        face_enabled: true,
    })
}

/// Everything a camera chain is built from. One instance, owned by the
/// registry; the composition root fills it in during boot.
pub(crate) struct CameraRegistryDeps {
    pub repos: Repositories,
    pub storage: Arc<dyn Storage>,
    pub event_bus: Arc<dyn EventBus>,
    pub hls_registry: HlsRegistry,
    pub clock: Arc<dyn Clock>,
    pub ingest: IngestConfig,
    pub shutdown: GracefulShutdown,
    /// Feed into the CV scheduler's keyframe stream; `None` when neither
    /// detection nor face recognition is enabled (no scheduler runs).
    pub cv_keyframes: Option<mpsc::Sender<SchedulerKeyframe>>,
    /// Global `detection.enabled` gate for the per-camera tee.
    pub detection_active: bool,
    /// Global `face.enabled` gate for the per-camera tee.
    pub face_active: bool,
    /// Per-camera `LumaDeltaGate` map bridging the CV scheduler's
    /// decoded-keyframe feed to the recorders' gates ([server/wiring]
    /// `MotionGateDirectory`); `start` registers a gate per
    /// `motion_gating = true` chain, `stop` removes it.
    pub motion_gates: Arc<MotionGateDirectory>,
    /// Feed into the audio analyzer's frame channel; `Some` iff
    /// `audio.enabled` ([cv/audio], [server/wiring] step 8). Its presence
    /// also switches on ingest audio demux (`RetinaCameraIngest::with_audio`)
    /// and installs the per-camera audio tee.
    pub audio_frames: Option<mpsc::Sender<falcon_stream::AudioFrameNotice>>,
    /// Live camera set (id, display name) driving MQTT HA discovery
    /// re-emission ([server/mqtt] A3); `None` when `[mqtt]` is absent.
    pub camera_set: Option<watch::Sender<Vec<(CameraId, String)>>>,
}

/// A running camera's handles: its chain token (a child of the root shutdown
/// token) and every task spawned for it.
struct CameraChain {
    name: String,
    token: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

pub(crate) struct CameraRegistry {
    deps: CameraRegistryDeps,
    chains: Mutex<HashMap<CameraId, CameraChain>>,
}

impl CameraRegistry {
    pub(crate) fn new(deps: CameraRegistryDeps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            chains: Mutex::new(HashMap::new()),
        })
    }

    /// Build and start `cfg`'s chain — ingest per URL scheme, muxer, motion
    /// gate, `Recorder`, HLS assembler bootstrap + register, `SegmentWritten`
    /// listener, keyframe broadcaster + CV feed when teed — on a new child
    /// token of the root, exactly as boot does (one code path for boot, add,
    /// and rebuild).
    ///
    /// A construction failure (unsupported scheme) returns before anything is
    /// registered or spawned, so the registry is left untouched.
    pub(crate) async fn start(&self, cfg: &CameraConfig) -> Result<(), WiringError> {
        // Fallible construction first: nothing is registered until the ingest
        // exists, so an error here leaves no trace. Ingest audio demux is on
        // iff the audio subsystem is (`audio.enabled` ⇒ `audio_frames`
        // exists, [stream/ingest] "Audio demux").
        let ingest = build_camera_ingest(cfg, &self.deps.ingest, self.deps.audio_frames.is_some())?;

        let mut chains = self.chains.lock().await;
        if chains.contains_key(&cfg.id) {
            return Err(WiringError::CameraAlreadyRunning(cfg.id));
        }

        let assembler = Arc::new(HlsAssembler::new(
            cfg.id,
            self.deps.storage.clone(),
            self.deps.repos.segments.clone(),
            self.deps.repos.recordings.clone(),
            cfg.segment_duration_seconds.ceil() as u32,
            HLS_WINDOW_SEGMENTS,
        ));
        if let Err(e) = assembler.bootstrap().await {
            warn!(camera_id = %cfg.id, error = %e, "hls assembler bootstrap failed");
        }
        self.deps.hls_registry.register(assembler.clone());

        let token = self.deps.shutdown.child_token();
        let mut tasks = Vec::new();

        // SegmentWritten bus listener keeping the assembler's window current.
        let bus_sub = self.deps.event_bus.subscribe();
        let bus_cancel = token.clone();
        tasks.push(spawn_chain_unit(
            "hls-bus-listener",
            self.deps.shutdown.clone(),
            token.clone(),
            async move {
                tokio::pin!(bus_sub);
                loop {
                    tokio::select! {
                        () = bus_cancel.cancelled() => break,
                        evt = bus_sub.next() => match evt {
                            Some(evt) => {
                                if let falcon_core::EventPayload::SegmentWritten(s) = &evt.payload {
                                    assembler.ingest_event(s);
                                }
                            }
                            None => break,
                        },
                    }
                }
            },
        ));

        let muxer = Arc::new(Mp4SegmentMuxer::new());
        let (motion, luma_gate) = select_motion_gate(cfg);
        if let Some(gate) = luma_gate {
            // Wire the gate into the decoded-keyframe feed; the matching
            // `remove` lives in `stop`, so rebuilds re-register cleanly.
            self.deps.motion_gates.insert(cfg.id, gate);
        }
        let recorder = Arc::new(Recorder::new(
            RecorderConfig {
                target_segment_duration: std::time::Duration::from_secs_f32(
                    cfg.segment_duration_seconds,
                ),
                ..RecorderConfig::defaults_for_camera(cfg.id)
            },
            self.deps.storage.clone(),
            muxer,
            motion,
            self.deps.repos.segments.clone(),
            self.deps.repos.recordings.clone(),
            self.deps.event_bus.clone(),
        ));

        let supervisor = CameraSupervisor::new(
            SupervisorConfig {
                camera_id: cfg.id,
                ..SupervisorConfig::default()
            },
            ingest,
            recorder,
            self.deps.repos.cameras.clone(),
            self.deps.event_bus.clone(),
            self.deps.clock.clone(),
        );

        // Per-camera keyframe-tee gate ([server/wiring] keyframe-tee row):
        // this camera's own broadcaster + a forwarder task feeding the CV
        // scheduler's channel, when the global switch and the per-camera
        // opt-in agree — or when the camera gates recording on motion, since
        // `LumaDeltaGate` consumes the scheduler's decoded keyframes
        // ([stream/keyframes] "Two consumers") and an unfed gate would skip
        // everything forever. Backpressure from a busy scheduler surfaces as
        // lag on this camera's broadcast ring, degrading `cv:keyframes:{id}`
        // — the same per-camera loss accounting as before.
        let tee = (self.deps.detection_active && cfg.detection_enabled)
            || (self.deps.face_active && cfg.face_enabled)
            || cfg.motion_gating;
        let supervisor = match (&self.deps.cv_keyframes, tee) {
            (Some(cv_tx), true) => {
                let broadcaster = Arc::new(
                    KeyframeBroadcaster::for_camera(cfg.id, KEYFRAME_RING_CAPACITY).with_health(
                        HealthSignal::new(
                            format!("cv:keyframes:{}", cfg.id),
                            self.deps.event_bus.clone(),
                        ),
                    ),
                );
                let mut sub = broadcaster.subscribe();
                let tx = cv_tx.clone();
                let fw_cancel = token.clone();
                tasks.push(spawn_chain_unit(
                    "cv-keyframe-forwarder",
                    self.deps.shutdown.clone(),
                    token.clone(),
                    async move {
                        loop {
                            tokio::select! {
                                () = fw_cancel.cancelled() => break,
                                notice = sub.next() => match notice {
                                    Some(n) => {
                                        let kf = SchedulerKeyframe {
                                            camera_id: n.camera_id,
                                            payload: n.payload,
                                            pts: n.pts,
                                        };
                                        tokio::select! {
                                            () = fw_cancel.cancelled() => break,
                                            sent = tx.send(kf) => {
                                                if sent.is_err() {
                                                    // Scheduler gone: the
                                                    // process is unwinding.
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    None => break,
                                },
                            }
                        }
                    },
                ));
                supervisor.with_keyframe_broadcaster(broadcaster)
            }
            _ => supervisor,
        };

        // Audio tee ([cv/audio], [stream/recording] "Audio track"): when the
        // audio subsystem is on, every chain's frame stream additionally
        // fans its audio frames out to the analyzer's shared channel — a
        // non-blocking `try_send`, so the analyzer can never backpressure
        // recording. A camera with no audio stream produces no notices.
        let supervisor = match &self.deps.audio_frames {
            Some(tx) => supervisor.with_audio_tee(tx.clone()),
            None => supervisor,
        };

        let sup_cancel = token.clone();
        tasks.push(spawn_chain(
            "camera-supervisor",
            self.deps.shutdown.clone(),
            token.clone(),
            async move { supervisor.run(sup_cancel).await },
        ));

        chains.insert(
            cfg.id,
            CameraChain {
                name: cfg.name.clone(),
                token,
                tasks,
            },
        );
        drop(chains);
        info!(camera_id = %cfg.id, camera = %cfg.name, "camera chain started");
        self.notify_camera_set().await;
        Ok(())
    }

    /// Teardown-then-rebuild — not in-place mutation (server/wiring.md): the
    /// old chain is cancelled and awaited, then a fresh chain is built from
    /// `cfg`. The rebuild is a recording boundary, not a data loss.
    pub(crate) async fn rebuild(&self, cfg: &CameraConfig) -> Result<(), WiringError> {
        self.stop(cfg.id).await;
        self.start(cfg).await
    }

    /// Cancel the camera's child token, await its chain with the bounded
    /// shutdown timeout, deregister its HLS assembler, and drop the handle
    /// (which drops the broadcaster and closes its CV feed). Returns whether
    /// a chain was running.
    pub(crate) async fn stop(&self, id: CameraId) -> bool {
        let chain = self.chains.lock().await.remove(&id);
        let Some(chain) = chain else {
            return false;
        };
        chain.token.cancel();
        let pending = await_with_timeout(chain.tasks, CHAIN_DRAIN_TIMEOUT).await;
        if pending > 0 {
            warn!(
                camera_id = %id,
                pending,
                "camera chain did not fully drain before the deadline"
            );
        }
        self.deps.hls_registry.deregister(id);
        self.deps.motion_gates.remove(id);
        info!(camera_id = %id, "camera chain stopped");
        self.notify_camera_set().await;
        true
    }

    /// Whether `id` currently has a running chain.
    #[cfg(test)]
    pub(crate) async fn is_running(&self, id: CameraId) -> bool {
        self.chains.lock().await.contains_key(&id)
    }

    /// Hand every remaining chain's join handles to the process-wide drain.
    /// Called after the root token has fired; the chains' child tokens are
    /// already cancelled by then.
    pub(crate) async fn drain_handles(&self) -> Vec<JoinHandle<()>> {
        let mut chains = self.chains.lock().await;
        chains.drain().flat_map(|(_, chain)| chain.tasks).collect()
    }

    /// Publish the live camera set to the MQTT discovery watch (no-op when
    /// `[mqtt]` is absent). Sorted by id so the set is deterministic.
    async fn notify_camera_set(&self) {
        let Some(tx) = &self.deps.camera_set else {
            return;
        };
        let mut set: Vec<(CameraId, String)> = self
            .chains
            .lock()
            .await
            .iter()
            .map(|(id, chain)| (*id, chain.name.clone()))
            .collect();
        set.sort_by_key(|(id, _)| id.to_string());
        let _ = tx.send(set);
    }
}

/// Supervision for camera-chain tasks, with one deviation from
/// [`falcon_core::spawn_supervised`]: an `Ok` exit after the chain's **own**
/// token was cancelled is a deliberate removal / rebuild, not a process
/// failure, and must not trip the root ([core/shutdown] D1 still holds for
/// every other exit — an error or an unexpected `Ok` triggers shutdown).
fn spawn_chain<F, T, E>(
    name: &'static str,
    shutdown: GracefulShutdown,
    chain_token: CancellationToken,
    fut: F,
) -> JoinHandle<()>
where
    F: Future<Output = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let span = tracing::info_span!(parent: tracing::Span::current(), "supervised", task = name);
    tokio::spawn(
        async move {
            match fut.await {
                Err(e) => {
                    error!(task = name, error = %e, "supervised task failed; triggering shutdown");
                    shutdown.trigger();
                }
                Ok(_) => {
                    if !chain_token.is_cancelled() && !shutdown.is_shutting_down() {
                        warn!(
                            task = name,
                            "supervised task exited Ok unexpectedly; triggering shutdown"
                        );
                        shutdown.trigger();
                    }
                }
            }
        }
        .instrument(span),
    )
}

/// [`spawn_chain`] for unit-returning futures (bus listener, CV forwarder).
fn spawn_chain_unit<F>(
    name: &'static str,
    shutdown: GracefulShutdown,
    chain_token: CancellationToken,
    fut: F,
) -> JoinHandle<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    spawn_chain(name, shutdown, chain_token, async move {
        fut.await;
        Ok::<(), std::convert::Infallible>(())
    })
}

/// The [`CameraLifecycle`] implementation handed to the GraphQL layer: maps
/// the committed DB row onto a [`CameraConfig`] (config-declared fields for
/// runtime cameras come from the pinned defaults) and drives the registry.
pub(crate) struct RegistryCameraLifecycle {
    registry: Arc<CameraRegistry>,
}

impl RegistryCameraLifecycle {
    pub(crate) fn new(registry: Arc<CameraRegistry>) -> Self {
        Self { registry }
    }
}

#[async_trait]
impl CameraLifecycle for RegistryCameraLifecycle {
    async fn camera_added(&self, camera: &falcon_db::Camera) -> Result<(), CameraLifecycleError> {
        let cfg =
            camera_config_from_row(camera).map_err(|e| CameraLifecycleError(e.to_string()))?;
        self.registry
            .start(&cfg)
            .await
            .map_err(|e| CameraLifecycleError(e.to_string()))
    }

    async fn camera_updated(&self, camera: &falcon_db::Camera) -> Result<(), CameraLifecycleError> {
        let cfg =
            camera_config_from_row(camera).map_err(|e| CameraLifecycleError(e.to_string()))?;
        self.registry
            .rebuild(&cfg)
            .await
            .map_err(|e| CameraLifecycleError(e.to_string()))
    }

    async fn camera_removed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        // Removing a camera that never ran (or already stopped) is a no-op.
        self.registry.stop(camera_id).await;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::time::Duration;

    use falcon_core::WallClock;
    use testkit::{TestInfra, synthetic_camera_config};

    use super::*;

    /// Fast synthetic cadence so recordings/segments appear within
    /// milliseconds, not the default one-keyframe-per-2s.
    fn fast_camera(id: CameraId, name: &str) -> CameraConfig {
        let mut cfg = synthetic_camera_config(id);
        cfg.name = name.to_string();
        cfg.url = Url::parse("synthetic://test/stream?fps=200&keyframe_every=5").unwrap();
        cfg.segment_duration_seconds = 1.0;
        cfg
    }

    async fn registry_over(
        infra: &TestInfra,
        shutdown: &GracefulShutdown,
        camera_set: Option<watch::Sender<Vec<(CameraId, String)>>>,
    ) -> Arc<CameraRegistry> {
        CameraRegistry::new(CameraRegistryDeps {
            repos: infra.repos.clone(),
            storage: infra.storage.clone(),
            event_bus: infra.bus.clone(),
            hls_registry: HlsRegistry::new(),
            clock: WallClock::shared(),
            ingest: IngestConfig::default(),
            shutdown: shutdown.clone(),
            cv_keyframes: None,
            detection_active: false,
            face_active: false,
            motion_gates: Arc::new(MotionGateDirectory::default()),
            audio_frames: None,
            camera_set,
        })
    }

    async fn segment_count(infra: &TestInfra, id: CameraId) -> usize {
        let recordings = infra
            .repos
            .recordings
            .list_for_camera(id, 50, 0)
            .await
            .unwrap();
        let mut n = 0;
        for rec in recordings {
            n += infra
                .repos
                .segments
                .list_for_recording(rec.id, 500, 0)
                .await
                .unwrap()
                .len();
        }
        n
    }

    async fn wait_for_segments(infra: &TestInfra, id: CameraId, at_least: usize) -> usize {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let n = segment_count(infra, id).await;
            if n >= at_least {
                return n;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "camera {id} produced only {n} segments before the deadline"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// S70: a camera added at runtime (no restart) begins recording — its
    /// chain writes recording + segment rows and registers an HLS assembler.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_added_camera_begins_recording() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown, None).await;

        let id = CameraId::new();
        let cfg = fast_camera(id, "runtime-cam");
        infra
            .insert_camera_row(&testkit::camera_row(id, "runtime-cam"))
            .await
            .unwrap();

        registry.start(&cfg).await.unwrap();
        assert!(registry.is_running(id).await);
        assert!(registry.deps.hls_registry.get(id).is_some());

        wait_for_segments(&infra, id, 2).await;

        registry.stop(id).await;
        assert!(
            !shutdown.is_shutting_down(),
            "camera lifecycle must not trip process shutdown"
        );
    }

    /// S70: a removed camera stops cleanly — tasks join, the HLS assembler
    /// deregisters, segment production halts, and the process keeps running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removed_camera_stops_cleanly_and_releases_resources() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown, None).await;

        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "doomed"))
            .await
            .unwrap();
        registry.start(&fast_camera(id, "doomed")).await.unwrap();
        wait_for_segments(&infra, id, 2).await;

        assert!(registry.stop(id).await, "a running chain was removed");
        assert!(!registry.is_running(id).await);
        assert!(
            registry.deps.hls_registry.get(id).is_none(),
            "assembler must deregister"
        );

        // `stop` awaited the chain, so segment production has genuinely
        // halted: the count is stable across a settle window.
        let after_stop = segment_count(&infra, id).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            segment_count(&infra, id).await,
            after_stop,
            "a removed camera must write no further segments"
        );
        assert!(
            !shutdown.is_shutting_down(),
            "deliberate removal must not trip process shutdown"
        );
    }

    /// S70: rebuilding one camera leaves its neighbor recording throughout,
    /// and the rebuilt camera picks its new settings up (a fresh recording —
    /// the rebuild is a recording boundary).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconfigured_camera_keeps_neighbors_running() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown, None).await;

        let (a, b) = (CameraId::new(), CameraId::new());
        for (id, name) in [(a, "cam-a"), (b, "cam-b")] {
            infra
                .insert_camera_row(&testkit::camera_row(id, name))
                .await
                .unwrap();
        }
        registry.start(&fast_camera(a, "cam-a")).await.unwrap();
        registry.start(&fast_camera(b, "cam-b")).await.unwrap();
        wait_for_segments(&infra, a, 2).await;
        let b_before = wait_for_segments(&infra, b, 2).await;

        // Reconfigure A (new name → new chain); B must keep recording.
        let mut new_cfg = fast_camera(a, "cam-a-renamed");
        new_cfg.segment_duration_seconds = 0.5;
        registry.rebuild(&new_cfg).await.unwrap();

        // A records again after the rebuild, into a *fresh* recording row —
        // the rebuild is a recording boundary, not silent continuation. The
        // new chain connects asynchronously, so poll.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let recordings_a = infra
                .repos
                .recordings
                .list_for_camera(a, 50, 0)
                .await
                .unwrap();
            if recordings_a.len() >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no new recording opened after the rebuild; got {}",
                recordings_a.len()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let a_after_rebuild = segment_count(&infra, a).await;
        wait_for_segments(&infra, a, a_after_rebuild + 1).await;
        // …and B never stopped.
        wait_for_segments(&infra, b, b_before + 1).await;
        assert!(!shutdown.is_shutting_down());

        registry.stop(a).await;
        registry.stop(b).await;
    }

    /// A chain construction failure (unsupported scheme) is an error that
    /// leaves the registry untouched — nothing registered, nothing spawned,
    /// process untouched (server/wiring.md pinned property).
    #[tokio::test]
    async fn failed_start_leaves_registry_untouched() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown, None).await;

        let id = CameraId::new();
        let mut cfg = fast_camera(id, "bad");
        cfg.url = Url::parse("http://cam.example/mjpeg").unwrap();

        let err = registry.start(&cfg).await.expect_err("must refuse");
        assert!(matches!(err, WiringError::UnsupportedCameraScheme(_)));
        assert!(!registry.is_running(id).await);
        assert!(registry.deps.hls_registry.get(id).is_none());
        assert!(!shutdown.is_shutting_down());
    }

    /// Double-start of the same camera is refused: the chain is cancelled,
    /// never detached — there can never be two chains for one `camera_id`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_start_for_the_same_camera_is_refused() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown, None).await;

        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "dup"))
            .await
            .unwrap();
        registry.start(&fast_camera(id, "dup")).await.unwrap();
        let err = registry
            .start(&fast_camera(id, "dup"))
            .await
            .expect_err("second start must fail");
        assert!(matches!(err, WiringError::CameraAlreadyRunning(_)));
        registry.stop(id).await;
    }

    /// S70 (MQTT side): every add / rebuild / remove publishes the live
    /// camera set on the discovery watch, so the publisher re-emits HA
    /// configs and clears removed cameras' ([server/mqtt] A3).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn camera_set_watch_tracks_lifecycle() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let (tx, mut rx) = watch::channel(Vec::new());
        let registry = registry_over(&infra, &shutdown, Some(tx)).await;

        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "watched"))
            .await
            .unwrap();
        registry.start(&fast_camera(id, "watched")).await.unwrap();
        rx.changed().await.unwrap();
        assert_eq!(
            rx.borrow_and_update().clone(),
            vec![(id, "watched".to_string())]
        );

        registry
            .rebuild(&fast_camera(id, "watched-renamed"))
            .await
            .unwrap();
        // The rebuild publishes twice (stop, then start); the final state
        // carries the new name.
        rx.changed().await.unwrap();
        let final_set = loop {
            let set = rx.borrow_and_update().clone();
            if set.first().map(|(_, name)| name.as_str()) == Some("watched-renamed") {
                break set;
            }
            rx.changed().await.unwrap();
        };
        assert_eq!(final_set, vec![(id, "watched-renamed".to_string())]);

        registry.stop(id).await;
        rx.changed().await.unwrap();
        assert!(rx.borrow_and_update().is_empty());
    }

    /// The DB-row → CameraConfig mapping pins the runtime-camera defaults.
    #[test]
    fn camera_config_from_row_uses_pinned_defaults() {
        let row = testkit::camera_row(CameraId::new(), "from-row");
        let cfg = camera_config_from_row(&row).unwrap();
        assert_eq!(cfg.id, row.id);
        assert_eq!(cfg.name, "from-row");
        assert_eq!(cfg.url.as_str(), row.url);
        assert_eq!(
            cfg.segment_duration_seconds,
            RUNTIME_CAMERA_SEGMENT_DURATION_SECONDS
        );
        assert_eq!(cfg.retention_days, 0, "runtime cameras keep forever");
        assert!(!cfg.motion_gating, "always record by default");
        assert!(cfg.detection_enabled);
        assert!(cfg.face_enabled);
    }

    #[test]
    fn camera_config_from_row_refuses_unparsable_urls() {
        let mut row = testkit::camera_row(CameraId::new(), "bad-url");
        row.url = "not a url".into();
        let err = camera_config_from_row(&row).expect_err("must refuse");
        assert!(matches!(err, WiringError::InvalidCameraUrl { .. }));
    }
}
