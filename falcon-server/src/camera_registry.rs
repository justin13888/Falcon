//! Runtime camera registry ([server/wiring](../../docs/server/wiring.md)
//! "Runtime camera lifecycle"): the live map from `camera_id` to that
//! camera's supervised chain (child cancellation token, task join handles,
//! HLS assembler registration, keyframe broadcaster + CV feed when teed).
//!
//! The reconciler (`crate::reconciler`) is its only driver: it starts,
//! rebuilds and stops chains to match the cameras stored in the database
//! (adr/0046), at boot, after each API write, and on its poll.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use falcon_core::{
    CameraConfig, CameraId, CameraStats, Clock, EventBus, GracefulShutdown, HealthSignal,
    IngestConfig, RecordingCursors, await_with_timeout,
};
use falcon_db::Repositories;
use falcon_ingest::KeyframeBroadcaster;
use falcon_live::{HlsAssembler, HlsRegistry, RecordedHls};
use falcon_media::{Mp4SegmentMuxer, VideoCodec};
use falcon_record::{CameraSupervisor, Recorder, RecorderConfig, SupervisorConfig};
use falcon_storage::ChunkStore;
use falcon_vision::{KeyframeCodec, SchedulerKeyframe};
use futures::StreamExt as _;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, info, warn};

use falcon_ingest::{build_camera_ingest, build_substream_ingest};

use crate::live_path::LivePath;
use crate::snapshots::Snapshots;
use crate::wiring::{
    AnalysisSource, MotionGateDirectory, WiringError, analysis_source, camera_motion,
};

/// Per-camera keyframe ring capacity ([stream/keyframes] Design): at one
/// keyframe every ~2s this is minutes of backlog before a lagging CV
/// consumer starts losing that camera's keyframes (counted + degraded via
/// `cv:keyframes:{id}` — never silent).
pub(crate) const KEYFRAME_RING_CAPACITY: usize = 128;

/// Bounded deadline when awaiting a removed / rebuilt camera's chain — the
/// same figure as the process-wide shutdown drain ([core/shutdown],
/// server/wiring.md runtime lifecycle).
const CHAIN_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Everything a camera chain is built from. One instance, owned by the
/// registry; the composition root fills it in during boot.
pub(crate) struct CameraRegistryDeps {
    pub repos: Repositories,
    /// Where recorders write chunks and HLS reads fragments (adr/0008).
    pub media: Arc<ChunkStore>,
    /// `storage.chunk_duration`, for every recorder.
    pub chunk_duration: std::time::Duration,
    pub event_bus: Arc<dyn EventBus>,
    pub hls_registry: HlsRegistry,
    pub clock: Arc<dyn Clock>,
    pub ingest: IngestConfig,
    pub shutdown: GracefulShutdown,
    /// Feed into the motion-gate decode pump's keyframe stream; `None`
    /// when no camera gates recording on motion (no pump runs).
    pub cv_keyframes: Option<mpsc::Sender<SchedulerKeyframe>>,
    /// The shared analysis rig (adr/0011); `None` when object detection is
    /// not running, so no camera is analysed.
    pub analysis: Option<Arc<crate::wiring::AnalysisRig>>,
    /// Per-camera `LumaDeltaGate` map bridging the CV scheduler's
    /// decoded-keyframe feed to the recorders' gates ([server/wiring]
    /// `MotionGateDirectory`); `start` registers a gate per
    /// chain whose recording settings use motion mode, `stop` removes it.
    pub motion_gates: Arc<MotionGateDirectory>,
    /// The keyframe decoder's codec capability, handed to every
    /// `LumaDeltaGate` so a camera whose stream codec the backend cannot
    /// decode fails open — records continuously — instead of holding `Idle`
    /// forever on a starved analysis feed ([stream/recording] D11,
    /// [server/wiring] matrix "Motion gate" row).
    pub analysis_capability: falcon_vision::AnalysisCapability,
    /// Feed into the audio analyzer's frame channel; `Some` iff
    /// `audio.enabled` ([cv/audio], [server/wiring] step 8). Its presence
    /// also switches on ingest audio demux (`RetinaCameraIngest::with_audio`)
    /// and installs the per-camera audio tee.
    pub audio_frames: Option<mpsc::Sender<falcon_ingest::AudioFrameNotice>>,
    /// CV-side per-camera teardown ([cv/pipeline] camera removal): `stop`
    /// invokes these so the detection scheduler and audio analyzer forget
    /// the camera's throttle/debounce/decode-health state instead of
    /// accumulating entries for removed cameras.
    pub cv_cleanup: Arc<crate::wiring::CameraCleanupHooks>,
    /// Shared per-camera recording positions ([core/recording-cursor]). The
    /// recorder publishes into this map; the CV scheduler and audio analyzer
    /// read from it to stamp `recording_id`/`segment_id` on their events.
    /// One map for the whole process, cloned to both sides.
    pub recording_cursors: RecordingCursors,
    /// Per-camera measurements behind the health API (adr/0060): `start`
    /// begins a meter the chain writes to, `stop` ends it.
    pub stats: CameraStats,
    /// The `storage:writes` health component every recorder reports to
    /// (adr/0072); `stop` clears the camera's cause.
    pub storage_writes: Arc<HealthSignal>,
    /// Each running camera's latest main keyframe, for the snapshot
    /// endpoint (adr/0065).
    pub snapshots: Arc<Snapshots>,
}

/// The revision of a chain that was ended; stored ones count from 1.
const HALTED: i64 = i64::MIN;

/// A running camera's handles: its chain token (a child of the generation's
/// shutdown token), every task spawned for it, and the stored configuration
/// revision it was built from.
struct CameraChain {
    /// [`HALTED`] once it was ended ahead of its teardown.
    revision: i64,
    token: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
}

pub(crate) struct CameraRegistry {
    deps: CameraRegistryDeps,
    chains: Mutex<HashMap<CameraId, CameraChain>>,
    /// Cameras another server records, whose stored footage this one serves
    /// (adr/0075).
    recorded_only: parking_lot::Mutex<HashSet<CameraId>>,
}

impl CameraRegistry {
    pub(crate) fn new(deps: CameraRegistryDeps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            chains: Mutex::new(HashMap::new()),
            recorded_only: parking_lot::Mutex::default(),
        })
    }

    /// Build and start `cfg`'s chain — ingest per URL scheme, muxer, motion
    /// gate, `Recorder`, live path, HLS assembler, keyframe broadcaster + CV
    /// feed when teed — on a new child token of the root, exactly as boot does (one code path for boot, add,
    /// and rebuild).
    ///
    /// A construction failure (unsupported scheme) returns before anything is
    /// registered or spawned, so the registry is left untouched.
    pub(crate) async fn start(&self, cfg: &CameraConfig, revision: i64) -> Result<(), WiringError> {
        // Fallible construction first: nothing is registered until the ingest
        // exists, so an error here leaves no trace. Ingest audio demux is on
        // iff the audio subsystem is (`audio.enabled` ⇒ `audio_frames`
        // exists, [stream/ingest] "Audio demux").
        let ingest = build_camera_ingest(cfg, &self.deps.ingest, self.deps.audio_frames.is_some())?;
        let analysed = self.deps.analysis.is_some() && cfg.detection_enabled;
        let substream = build_substream_ingest(cfg, &self.deps.ingest)?;
        // The analyzer and the ONVIF event driver share one device motion:
        // the driver delivers the device's motion, the analyzer reads it
        // (adr/0035).
        let motion = camera_motion(cfg, &self.deps.analysis_capability, analysed);

        let mut chains = self.chains.lock().await;
        if chains.contains_key(&cfg.id) {
            return Err(WiringError::CameraAlreadyRunning(cfg.id));
        }

        let meter = self.deps.stats.track(cfg.id);
        let token = self.deps.shutdown.child_token();
        let mut tasks = Vec::new();

        // Live view takes its frames beside the recorder, from the same
        // sessions (adr/0068).
        let live = LivePath::new(cfg, ingest, substream, analysed);
        for (name, factory) in live.tasks(&token) {
            tasks.push(spawn_chain(name, token.clone(), factory));
        }
        let (ingest, substream) = (live.main, live.analysed_substream);
        let recorded = self.recorded(cfg.id);
        self.recorded_only.lock().remove(&cfg.id);
        self.deps
            .hls_registry
            .register(Arc::new(live.streams.into_iter().fold(
                HlsAssembler::new(cfg.id, recorded),
                |assembler, (kind, stream)| assembler.with_live(kind, stream),
            )));

        let muxer = Arc::new(Mp4SegmentMuxer::new());
        if let Some(gate) = motion.selected.luma.clone() {
            // Wire the gate into the decoded-keyframe feed; the matching
            // `remove` lives in `stop`, so rebuilds re-register cleanly.
            self.deps.motion_gates.insert(cfg.id, gate);
        }
        // The pull-point driver rides the camera's own shutdown token, so a
        // runtime rebuild or removal tears the subscription down with the
        // rest of the chain rather than leaking one per rebuild.
        if let Some(source) = motion.onvif_source(cfg) {
            let events_cancel = token.clone();
            tasks.push(spawn_chain("onvif-events", token.clone(), move || {
                Some(source.clone().run(events_cancel.clone()))
            }));
        }
        let recorder = Arc::new(
            Recorder::new(
                RecorderConfig {
                    target_segment_duration: std::time::Duration::from_secs_f32(
                        cfg.segment_duration_seconds,
                    ),
                    chunk_duration: self.deps.chunk_duration,
                    ..RecorderConfig::defaults_for_camera(cfg.id)
                },
                self.deps.media.clone(),
                muxer,
                motion.selected.gate.clone(),
                self.deps.repos.segments.clone(),
                self.deps.repos.chunks.clone(),
                self.deps.repos.recordings.clone(),
                self.deps.event_bus.clone(),
            )
            .with_cursors(self.deps.recording_cursors.clone())
            .with_meter(meter.clone())
            .with_storage_health(self.deps.storage_writes.clone()),
        );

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
        )
        .with_meter(meter.clone());

        // Per-camera keyframe tee ([server/wiring] keyframe-tee row): every
        // camera holds its latest keyframe for snapshots (adr/0065); a
        // motion-mode camera's keyframes feed the decode pump, since
        // `LumaDeltaGate` consumes its decoded keyframes ([stream/keyframes]
        // "Two consumers") and an unfed gate would mark no chunk as motion;
        // an analysed camera without a substream is analysed on its
        // main-stream keyframes (adr/0011). Backpressure from a busy pump
        // surfaces as lag on this camera's broadcast ring, degrading
        // `cv:keyframes:{id}`.
        let pump = self
            .deps
            .cv_keyframes
            .as_ref()
            .filter(|_| cfg.recording.uses_motion());
        let source = analysis_source(analysed, substream.is_some());
        let broadcaster = Arc::new(
            KeyframeBroadcaster::for_camera(cfg.id, KEYFRAME_RING_CAPACITY).with_health(
                HealthSignal::new(
                    format!("cv:keyframes:{}", cfg.id),
                    self.deps.event_bus.clone(),
                ),
            ),
        );
        {
            let tap = self.deps.snapshots.tap(cfg.id, cfg.masks.clone());
            let (broadcaster, cancel) = (broadcaster.clone(), token.clone());
            tasks.push(spawn_chain("snapshot-tap", token.clone(), move || {
                let (tap, cancel) = (tap.clone(), cancel.clone());
                let mut keyframes = broadcaster.subscribe();
                Some(async move {
                    while let Some(Some(keyframe)) =
                        cancel.run_until_cancelled(keyframes.next()).await
                    {
                        tap.hold(keyframe);
                    }
                })
            }));
        }
        if let Some(rig) = &self.deps.analysis {
            let keyframes =
                (source == AnalysisSource::MainKeyframes).then(|| broadcaster.subscribe());
            for (name, factory) in rig.camera_tasks(
                cfg,
                substream,
                keyframes,
                motion.device.clone(),
                &meter,
                &token,
            ) {
                tasks.push(spawn_chain(name, token.clone(), factory));
            }
        }
        if let Some(cv_tx) = pump {
            {
                let broadcaster = broadcaster.clone();
                let mut first_sub = Some(broadcaster.subscribe());
                let (cv_tx, cancel) = (cv_tx.clone(), token.clone());
                tasks.push(spawn_chain(
                    "cv-keyframe-forwarder",
                    token.clone(),
                    move || {
                        let mut sub = first_sub.take().unwrap_or_else(|| broadcaster.subscribe());
                        let (tx, fw_cancel) = (cv_tx.clone(), cancel.clone());
                        Some(async move {
                            loop {
                                tokio::select! {
                                    () = fw_cancel.cancelled() => break,
                                    notice = sub.next() => match notice {
                                        Some(n) => {
                                            let kf = SchedulerKeyframe {
                                                camera_id: n.camera_id,
                                                // Exhaustive codec mirror
                                                // (cv/pipeline.md D1): a new
                                                // stream codec fails to compile
                                                // here, never silently
                                                // misroutes past the codec
                                                // gate (D7).
                                                codec: match n.codec {
                                                    VideoCodec::H264 => KeyframeCodec::H264,
                                                    VideoCodec::H265 => KeyframeCodec::H265,
                                                },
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
                        })
                    },
                ));
            }
        }
        let supervisor = supervisor.with_keyframe_broadcaster(broadcaster);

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
        let supervisor = Arc::new(supervisor);
        tasks.push(spawn_chain("camera-supervisor", token.clone(), move || {
            let (supervisor, cancel) = (supervisor.clone(), sup_cancel.clone());
            Some(async move { supervisor.run(cancel).await })
        }));

        chains.insert(
            cfg.id,
            CameraChain {
                revision,
                token,
                tasks,
            },
        );
        drop(chains);
        info!(camera_id = %cfg.id, camera = %cfg.name, "camera chain started");
        Ok(())
    }

    /// How sessions with the cameras are opened.
    pub(crate) fn ingest(&self) -> &IngestConfig {
        &self.deps.ingest
    }

    fn recorded(&self, id: CameraId) -> RecordedHls {
        RecordedHls::new(
            id,
            self.deps.media.clone(),
            self.deps.repos.segments.clone(),
            self.deps.repos.recordings.clone(),
            self.deps.hls_registry.cache(),
        )
    }

    /// Serve the stored footage of `ids`, cameras other servers record, and
    /// of no other camera that is not running here.
    pub(crate) fn serve_recorded(&self, ids: HashSet<CameraId>) {
        let mut served = self.recorded_only.lock();
        for gone in served.difference(&ids) {
            self.deps.hls_registry.deregister(*gone);
        }
        for id in ids.difference(&served) {
            self.deps
                .hls_registry
                .register(Arc::new(HlsAssembler::new(*id, self.recorded(*id))));
        }
        *served = ids;
    }

    /// End every chain `keep` does not name, at once and without waiting for
    /// it: this server lost the right to record it (adr/0075). [`Self::stop`]
    /// still clears up after each, and until then a chain ended here has no
    /// revision the store could name.
    pub(crate) async fn halt(&self, keep: impl Fn(CameraId) -> bool) {
        for (id, chain) in self.chains.lock().await.iter_mut() {
            if !keep(*id) {
                chain.token.cancel();
                chain.revision = HALTED;
            }
        }
    }

    /// Teardown-then-rebuild — not in-place mutation (server/wiring.md): the
    /// old chain is cancelled and awaited, then a fresh chain is built from
    /// `cfg`. The rebuild is a recording boundary, not a data loss.
    pub(crate) async fn rebuild(
        &self,
        cfg: &CameraConfig,
        revision: i64,
    ) -> Result<(), WiringError> {
        self.stop(cfg.id).await;
        self.start(cfg, revision).await
    }

    /// The configuration revision each running chain was built from
    /// (adr/0046): the reconciler rebuilds a chain whose stored revision
    /// moved on.
    pub(crate) async fn running_revisions(&self) -> HashMap<CameraId, i64> {
        self.chains
            .lock()
            .await
            .iter()
            .map(|(id, chain)| (*id, chain.revision))
            .collect()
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
        self.deps.stats.forget(id);
        self.deps
            .storage_writes
            .recover_cause(id.to_string(), "the camera is no longer recorded");
        self.deps.snapshots.remove(id);
        // CV-side per-camera state (scheduler + audio analyzer maps, shared
        // `cv:camera:{id}` health entry) is forgotten with the chain
        // ([cv/pipeline] camera removal). A rebuild re-creates it lazily
        // from the fresh chain's first frames.
        self.deps.cv_cleanup.camera_removed(id);
        info!(camera_id = %id, "camera chain stopped");
        true
    }

    /// How many cameras have a running chain: the cameras this process owns
    /// (`/readyz`, adr/0076).
    pub(crate) async fn running_count(&self) -> usize {
        self.chains.lock().await.len()
    }

    /// Whether `id`'s footage plays from here.
    #[cfg(test)]
    pub(crate) fn serves(&self, id: CameraId) -> bool {
        self.deps.hls_registry.get(id).is_some()
    }

    /// Whether `id` currently has a running chain.
    #[cfg(test)]
    pub(crate) async fn is_running(&self, id: CameraId) -> bool {
        self.chains.lock().await.contains_key(&id)
    }

    /// Stop every chain, releasing what each holds in the process-wide HLS
    /// registry: the end of a runtime generation (adr/0046).
    pub(crate) async fn stop_all(&self) {
        let ids: Vec<CameraId> = self.chains.lock().await.keys().copied().collect();
        // Together: another server may be waiting for all of them.
        futures::future::join_all(ids.into_iter().map(|id| self.stop(id))).await;
        self.serve_recorded(HashSet::new());
    }

    /// Hand every remaining chain's join handles to the process-wide drain.
    /// Called after the root token has fired; the chains' child tokens are
    /// already cancelled by then.
    pub(crate) async fn drain_handles(&self) -> Vec<JoinHandle<()>> {
        let mut chains = self.chains.lock().await;
        chains.drain().flat_map(|(_, chain)| chain.tasks).collect()
    }
}

/// Supervision for a camera-chain task (adr/0054): [`falcon_core::supervise`]
/// under the chain's **own** token, so a removal or rebuild ends it and any
/// other exit restarts it with jittered backoff. Every chain task's factory
/// can make it again, including the analyzer and its feed, which share the
/// chain's analysis channel behind locks.
fn spawn_chain<F, Fut>(
    name: &'static str,
    chain_token: CancellationToken,
    factory: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Option<Fut> + Send + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: falcon_core::TaskExit,
{
    let span = tracing::info_span!(parent: tracing::Span::current(), "supervised", task = name);
    let backoff =
        falcon_core::Backoff::new(falcon_core::RESTART_INITIAL, falcon_core::RESTART_MAX, 2.0);
    tokio::spawn(falcon_core::supervise(name, chain_token, backoff, factory).instrument(span))
}

/// A registry over `infra` for tests, analysing with `analysis` when given.
#[cfg(test)]
pub(crate) fn test_registry(
    infra: &testkit::TestInfra,
    shutdown: &GracefulShutdown,
    analysis: Option<Arc<crate::wiring::AnalysisRig>>,
) -> Arc<CameraRegistry> {
    CameraRegistry::new(CameraRegistryDeps {
        repos: infra.repos.clone(),
        media: infra.media.clone(),
        chunk_duration: std::time::Duration::from_secs(60),
        event_bus: infra.bus.clone(),
        hls_registry: HlsRegistry::new(0),
        clock: falcon_core::WallClock::shared(),
        ingest: IngestConfig::default(),
        shutdown: shutdown.clone(),
        cv_keyframes: None,
        analysis,
        motion_gates: Arc::new(MotionGateDirectory::default()),
        // Test chains run synthetic H.264 streams on the CPU backend's
        // capability, so no gate ever fails open for codec reasons.
        analysis_capability: falcon_vision::AnalysisCapability {
            backend: "openh264".to_string(),
            codecs: vec![VideoCodec::H264],
        },
        audio_frames: None,
        cv_cleanup: Arc::default(),
        recording_cursors: RecordingCursors::new(),
        stats: CameraStats::new(),
        storage_writes: Arc::new(HealthSignal::new("storage:writes", infra.bus.clone())),
        snapshots: Arc::new(Snapshots::new(falcon_core::WallClock::shared())),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use testkit::{TestInfra, synthetic_camera_config};
    use url::Url;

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

    async fn registry_over(infra: &TestInfra, shutdown: &GracefulShutdown) -> Arc<CameraRegistry> {
        registry_with(infra, shutdown, None)
    }

    fn registry_with(
        infra: &TestInfra,
        shutdown: &GracefulShutdown,
        analysis: Option<Arc<crate::wiring::AnalysisRig>>,
    ) -> Arc<CameraRegistry> {
        test_registry(infra, shutdown, analysis)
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
        let registry = registry_over(&infra, &shutdown).await;

        let id = CameraId::new();
        let cfg = fast_camera(id, "runtime-cam");
        infra
            .insert_camera_row(&testkit::camera_row(id, "runtime-cam"))
            .await
            .unwrap();

        registry.start(&cfg, 1).await.unwrap();
        assert!(registry.is_running(id).await);
        assert!(registry.deps.hls_registry.get(id).is_some());

        wait_for_segments(&infra, id, 2).await;

        registry.stop(id).await;
        assert!(
            !shutdown.is_shutting_down(),
            "camera lifecycle must not trip process shutdown"
        );
    }

    /// adr/0060: a running chain reports its stream's rate and its footage,
    /// and stops being reported once it stops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_camera_is_measured_until_it_stops() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;
        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "measured"))
            .await
            .unwrap();
        assert!(registry.deps.stats.snapshot(id).is_none());
        registry
            .start(&fast_camera(id, "measured"), 1)
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let snapshot = registry.deps.stats.snapshot(id).unwrap();
            if let (Some(rate), Some(_)) = (snapshot.stream, snapshot.last_footage_at)
                && rate.frames_per_second > 0.0
                && rate.bits_per_second > 0.0
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "never measured: {snapshot:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        registry.stop(id).await;
        assert!(registry.deps.stats.snapshot(id).is_none());
    }

    /// adr/0072: a camera stopped while its store failed does not leave
    /// `storage:writes` degraded, and another camera's failure stands.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stopped_camera_leaves_no_storage_fault_behind() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;
        let health = &registry.deps.storage_writes;
        let ids = [CameraId::new(), CameraId::new()];
        for (id, name) in ids.into_iter().zip(["one", "two"]) {
            infra
                .insert_camera_row(&testkit::camera_row(id, name))
                .await
                .unwrap();
            registry.start(&fast_camera(id, name), 1).await.unwrap();
            health.degrade_cause(id.to_string(), "full");
        }
        registry.stop(ids[0]).await;
        assert!(health.is_degraded());
        registry.stop(ids[1]).await;
        assert!(!health.is_degraded());
    }

    /// adr/0065: every running camera's main keyframes reach the snapshot
    /// source, whatever else reads them, until it stops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_running_camera_answers_snapshots_until_it_stops() {
        use falcon_api::{SnapshotError, SnapshotSource as _};
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;
        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "shown"))
            .await
            .unwrap();
        registry.start(&fast_camera(id, "shown"), 1).await.unwrap();
        // The synthetic stream's access units are not pictures, so a held
        // one is refused as undecodable rather than as missing.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while registry.deps.snapshots.snapshot(id).await != Err(SnapshotError::Undecodable) {
            assert!(std::time::Instant::now() < deadline, "no keyframe was held");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        registry.stop(id).await;
        assert_eq!(
            registry.deps.snapshots.snapshot(id).await,
            Err(SnapshotError::NoKeyframe)
        );
    }

    /// S70: a removed camera stops cleanly — tasks join, the HLS assembler
    /// deregisters, segment production halts, and the process keeps running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removed_camera_stops_cleanly_and_releases_resources() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;

        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "doomed"))
            .await
            .unwrap();
        registry.start(&fast_camera(id, "doomed"), 1).await.unwrap();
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
        let registry = registry_over(&infra, &shutdown).await;

        let (a, b) = (CameraId::new(), CameraId::new());
        for (id, name) in [(a, "cam-a"), (b, "cam-b")] {
            infra
                .insert_camera_row(&testkit::camera_row(id, name))
                .await
                .unwrap();
        }
        registry.start(&fast_camera(a, "cam-a"), 1).await.unwrap();
        registry.start(&fast_camera(b, "cam-b"), 1).await.unwrap();
        wait_for_segments(&infra, a, 2).await;
        let b_before = wait_for_segments(&infra, b, 2).await;

        // Reconfigure A (new name → new chain); B must keep recording.
        let mut new_cfg = fast_camera(a, "cam-a-renamed");
        new_cfg.segment_duration_seconds = 0.5;
        registry.rebuild(&new_cfg, 2).await.unwrap();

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
        let registry = registry_over(&infra, &shutdown).await;

        let id = CameraId::new();
        let mut cfg = fast_camera(id, "bad");
        cfg.url = Url::parse("http://cam.example/mjpeg").unwrap();

        let err = registry.start(&cfg, 1).await.expect_err("must refuse");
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
        let registry = registry_over(&infra, &shutdown).await;

        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "dup"))
            .await
            .unwrap();
        registry.start(&fast_camera(id, "dup"), 1).await.unwrap();
        let err = registry
            .start(&fast_camera(id, "dup"), 1)
            .await
            .expect_err("second start must fail");
        assert!(matches!(err, WiringError::CameraAlreadyRunning(_)));
        registry.stop(id).await;
    }

    /// Detects nothing: these chains never decode a real picture.
    struct NoDetector;

    impl falcon_vision::BatchDetector for NoDetector {
        fn detect_batch(
            &self,
            crops: &[image::RgbImage],
        ) -> Result<Vec<Vec<falcon_vision::Detection>>, falcon_vision::CvError> {
            Ok(vec![Vec::new(); crops.len()])
        }
        fn input_size(&self) -> u32 {
            320
        }
        fn name(&self) -> &'static str {
            "none"
        }
    }

    /// Start `cfg` under a registry running an analysis rig, and wait for
    /// its analyzer to report on `cv:camera:{id}`. Synthetic access units
    /// are not H.264 pictures, so an analyzer that receives them degrades
    /// its decode health: the report proves the chain fed it.
    async fn analyzer_reports(cfg: &CameraConfig, within: Duration) -> bool {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let rig = Arc::new(crate::wiring::test_rig(Arc::new(NoDetector), &infra));
        let registry = registry_with(&infra, &shutdown, Some(rig));
        infra
            .insert_camera_row(&testkit::camera_row(cfg.id, &cfg.name))
            .await
            .unwrap();
        let component = format!("cv:camera:{}", cfg.id);
        let mut events = infra.bus.subscribe();
        registry.start(cfg, 1).await.unwrap();
        let reported = tokio::time::timeout(within, async {
            while let Some(evt) = events.next().await {
                if let falcon_core::EventPayload::SystemHealth(h) = &evt.payload
                    && h.component == component
                {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false);
        registry.stop(cfg.id).await;
        assert!(!shutdown.is_shutting_down());
        reported
    }

    /// A camera without a substream is analysed on its main stream's
    /// keyframes: the chain creates a keyframe broadcaster for it even
    /// though no motion-gate pump runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_camera_without_a_substream_is_analysed_on_its_keyframes() {
        let cfg = fast_camera(CameraId::new(), "keyframes-only");
        assert!(!cfg.recording.uses_motion());
        assert!(
            analyzer_reports(&cfg, Duration::from_secs(10)).await,
            "the analyzer was never fed"
        );
    }

    /// A camera with a substream is analysed on it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_camera_with_a_substream_is_analysed_on_it() {
        let mut cfg = fast_camera(CameraId::new(), "substream");
        // One main-stream keyframe at most in the window: fewer than the
        // decode-failure threshold, so only the substream can trip it.
        cfg.url = Url::parse("synthetic://test/stream?fps=200&keyframe_every=100000").unwrap();
        cfg.substream_url = Some(Url::parse("synthetic://test/sub?fps=200").unwrap());
        assert!(
            analyzer_reports(&cfg, Duration::from_secs(10)).await,
            "the analyzer was never fed"
        );
    }

    /// A camera that opted out of detection runs no analyzer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_camera_without_detection_is_not_analysed() {
        let mut cfg = fast_camera(CameraId::new(), "unanalysed");
        cfg.detection_enabled = false;
        assert!(!analyzer_reports(&cfg, Duration::from_secs(2)).await);
    }
}
