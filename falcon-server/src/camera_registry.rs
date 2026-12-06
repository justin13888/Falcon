//! Runtime camera registry ([server/wiring](../../docs/server/wiring.md)
//! "Runtime camera lifecycle"): the live map from `camera_id` to that
//! camera's supervised chain (child cancellation token, task join handles,
//! HLS assembler registration, keyframe broadcaster + CV feed when teed).
//!
//! Boot populates it — once per configured camera, then once per DB-only
//! camera row created through the API in an earlier run — and afterwards it
//! is the **single mutation point**: the API's camera writes reach it
//! through the [`falcon_api::CameraLifecycle`] handle in `ApiContext`
//! and start, rebuild, or tear down chains while the process keeps running.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use falcon_api::{CameraLifecycle, CameraLifecycleError};
use falcon_core::{
    CameraConfig, CameraId, Clock, EventBus, GracefulShutdown, HealthSignal, IngestConfig,
    RecordingCursors, RtspTransport, await_with_timeout,
};
use falcon_db::Repositories;
use falcon_ingest::KeyframeBroadcaster;
use falcon_live::{HlsAssembler, HlsRegistry};
use falcon_media::{Mp4SegmentMuxer, VideoCodec};
use falcon_record::{CameraSupervisor, Recorder, RecorderConfig, SupervisorConfig};
use falcon_storage::ChunkStore;
use falcon_vision::{KeyframeCodec, SchedulerKeyframe};
use futures::StreamExt as _;
use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, error, info, warn};
use url::Url;

use falcon_ingest::{build_camera_ingest, build_substream_ingest};

use crate::wiring::{
    AnalysisSource, MotionGateDirectory, WiringError, camera_motion, chain_analysis,
};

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
/// - continuous recording kept forever (a runtime camera is never silently
///   deleted; set its recording settings through the API to opt into
///   retention, adr/0043),
/// - detection and face opted **in** (still gated on the global
///   `detection.enabled` / `face.enabled` switches).
pub(crate) const RUNTIME_CAMERA_SEGMENT_DURATION_SECONDS: f32 = 2.0;

/// LL-HLS part target for a DB-only camera, matching the config default
/// (configuration.md `cameras.*.part_duration_seconds`).
pub(crate) const RUNTIME_CAMERA_PART_DURATION_SECONDS: f32 = 0.5;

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
        // A camera row carries one URL, so a runtime camera is analysed on
        // its main-stream keyframes; give it a substream through the config
        // file (configuration.md `substream_url`) until camera settings
        // move into the database.
        substream_url: None,
        username: None,
        password_env: None,
        // Runtime cameras have no ONVIF endpoint: pull-point events are
        // configured per camera in the config file only
        // (configuration.md `onvif_url`).
        onvif_url: None,
        onvif_events: false,
        motion_source: falcon_core::MotionSource::Luma,
        onvif_motion_hold_seconds: 5.0,
        onvif_max_alarm_seconds: 300.0,
        transport: match row.transport.as_str() {
            "udp" => RtspTransport::Udp,
            _ => RtspTransport::Tcp,
        },
        segment_duration_seconds: RUNTIME_CAMERA_SEGMENT_DURATION_SECONDS,
        llhls: false,
        part_duration_seconds: RUNTIME_CAMERA_PART_DURATION_SECONDS,
        recording: falcon_core::RecordingSettings::keep_forever(),
        motion_sensitivity: 0.02,
        motion_luma_threshold: 12,
        motion_cooldown_seconds: 10.0,
        // `addCamera` carries no zones: a runtime camera runs zoneless (the
        // implicit whole-frame zone — moot unless its recording settings
        // use motion mode). Declare the camera in config to give it zones. Masks set
        // through the API apply at start like zone overrides.
        zones: Vec::new(),
        masks: Vec::new(),
        detection_enabled: true,
        face_enabled: true,
    })
}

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
}

/// A running camera's handles: its chain token (a child of the root shutdown
/// token), every task spawned for it, and the **base** configuration the
/// chain was requested with — config-file values for declared cameras, the
/// pinned runtime defaults for DB-only ones, *without* the `zones_json`
/// override baked in. `rebuild_current` restarts from this base so
/// [`CameraRegistry::start`] re-reads the override fresh (a cleared override
/// must fall back to the base zones, not to a stale copy of the old
/// override).
struct CameraChain {
    base_cfg: CameraConfig,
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
    pub(crate) async fn start(&self, base_cfg: &CameraConfig) -> Result<(), WiringError> {
        // Apply the camera's `zones_json` override, when one is set: DB
        // zones written by `setCameraZones` are authoritative over the
        // base (config-file) zones (stream/recording.md precedence rule).
        // Every chain build — boot, addCamera, rebuild — goes through this
        // one merge point.
        let cfg = &self.config_with_zone_override(base_cfg).await?;
        // Fallible construction first: nothing is registered until the ingest
        // exists, so an error here leaves no trace. Ingest audio demux is on
        // iff the audio subsystem is (`audio.enabled` ⇒ `audio_frames`
        // exists, [stream/ingest] "Audio demux").
        let ingest = build_camera_ingest(cfg, &self.deps.ingest, self.deps.audio_frames.is_some())?;
        let analysed = self.deps.analysis.is_some() && cfg.detection_enabled;
        let substream = if analysed {
            build_substream_ingest(cfg, &self.deps.ingest)?
        } else {
            None
        };
        // The analyzer and the ONVIF event driver share one device motion:
        // the driver delivers the device's motion, the analyzer reads it
        // (adr/0035).
        let motion = camera_motion(cfg, &self.deps.analysis_capability, analysed);

        let mut chains = self.chains.lock().await;
        if chains.contains_key(&cfg.id) {
            return Err(WiringError::CameraAlreadyRunning(cfg.id));
        }

        let mut built = HlsAssembler::new(
            cfg.id,
            self.deps.media.clone(),
            self.deps.repos.segments.clone(),
            self.deps.repos.recordings.clone(),
            cfg.segment_duration_seconds.ceil() as u32,
            HLS_WINDOW_SEGMENTS,
        );
        // PART-TARGET must match what the recorder actually cuts: the
        // playlist's part cadence is a promise about the media
        // ([stream/hls] `EXT-X-PART-INF`). Opt-in per camera, so a plain-HLS
        // camera advertises nothing it does not serve (configuration.md
        // `cameras.*.llhls`).
        if cfg.llhls {
            built = built.with_part_target(std::time::Duration::from_secs_f32(
                cfg.part_duration_seconds,
            ));
        }
        let assembler = Arc::new(built);
        if let Err(e) = assembler.bootstrap().await {
            warn!(camera_id = %cfg.id, error = %e, "hls assembler bootstrap failed");
        }
        self.deps.hls_registry.register(assembler.clone());

        let token = self.deps.shutdown.child_token();
        let mut tasks = Vec::new();

        // SegmentWritten bus listener keeping the assembler's window current.
        let bus_sub = self.deps.event_bus.subscribe();
        let bus_cancel = token.clone();
        let bus_assembler = assembler.clone();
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
                                    bus_assembler.ingest_event(s);
                                }
                            }
                            None => break,
                        },
                    }
                }
            },
        ));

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
            tasks.push(spawn_chain_unit(
                "onvif-events",
                self.deps.shutdown.clone(),
                token.clone(),
                source.run(events_cancel),
            ));
        }
        let recorder = Arc::new(
            Recorder::new(
                RecorderConfig {
                    target_segment_duration: std::time::Duration::from_secs_f32(
                        cfg.segment_duration_seconds,
                    ),
                    // With LL-HLS off the recorder does not cut parts at
                    // all, so the segment it stores is the single
                    // `moof`+`mdat` the pre-LL-HLS recorder wrote. Passing
                    // the segment target here instead only made the part cut
                    // fire first whenever the GOP did not divide it evenly.
                    part_duration: cfg
                        .llhls
                        .then(|| std::time::Duration::from_secs_f32(cfg.part_duration_seconds)),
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
            // Parts go straight to this camera's assembler, in memory: the
            // live edge serves them while the segment they belong to is
            // still being recorded ([stream/hls] `EXT-X-PART`).
            .with_parts(assembler.clone()),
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
        );

        // Per-camera keyframe tee ([server/wiring] keyframe-tee row): a
        // motion-gated camera's keyframes feed the decode pump, since
        // `LumaDeltaGate` consumes its decoded keyframes ([stream/keyframes]
        // "Two consumers") and an unfed gate would skip everything forever;
        // an analysed camera without a substream is analysed on its
        // main-stream keyframes (adr/0011). Backpressure from a busy pump
        // surfaces as lag on this camera's broadcast ring, degrading
        // `cv:keyframes:{id}`.
        let pump = self
            .deps
            .cv_keyframes
            .as_ref()
            .filter(|_| cfg.recording.uses_motion());
        let plan = chain_analysis(analysed, substream.is_some(), pump.is_some());
        let broadcaster = plan.broadcaster.then(|| {
            Arc::new(
                KeyframeBroadcaster::for_camera(cfg.id, KEYFRAME_RING_CAPACITY).with_health(
                    HealthSignal::new(
                        format!("cv:keyframes:{}", cfg.id),
                        self.deps.event_bus.clone(),
                    ),
                ),
            )
        });
        if let Some(rig) = &self.deps.analysis {
            let keyframes = broadcaster
                .as_ref()
                .filter(|_| plan.source == AnalysisSource::MainKeyframes)
                .map(|b| b.subscribe());
            for (name, task) in
                rig.camera_tasks(cfg, substream, keyframes, motion.device.clone(), &token)
            {
                tasks.push(spawn_chain_unit(
                    name,
                    self.deps.shutdown.clone(),
                    token.clone(),
                    task,
                ));
            }
        }
        if let (Some(cv_tx), Some(broadcaster)) = (pump, &broadcaster) {
            {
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
                    },
                ));
            }
        }
        let supervisor = match broadcaster {
            Some(broadcaster) => supervisor.with_keyframe_broadcaster(broadcaster),
            None => supervisor,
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
                base_cfg: base_cfg.clone(),
                token,
                tasks,
            },
        );
        drop(chains);
        info!(camera_id = %cfg.id, camera = %cfg.name, "camera chain started");
        Ok(())
    }

    /// Resolve the camera's effective configuration: when the `cameras` row
    /// carries a `zones_json` override (written by `setCameraZones`), it
    /// replaces the base config's zone list — DB zones are authoritative
    /// over config zones until cleared (stream/recording.md precedence
    /// rule). The override is re-validated with the config loader's own
    /// zone rules: the mutations validate before writing, so a failure here
    /// means an out-of-band edit, and a zone that could never fire must
    /// abort the chain build rather than silently never record. The
    /// `masks_json` override (adr/0038) replaces the base masks the same way.
    /// The `recording_json` override (adr/0043) replaces the base recording
    /// settings, which choose the motion gate; one that does not parse is
    /// logged and the base settings kept, because the recorder writes every
    /// frame whatever the mode and must not stop over a marking choice.
    async fn config_with_zone_override(
        &self,
        base_cfg: &CameraConfig,
    ) -> Result<CameraConfig, WiringError> {
        let zones = match self.deps.repos.cameras.get_zones(base_cfg.id).await {
            Ok(zones) => zones,
            // No row yet (defensive: boot reconciles rows before starting
            // chains) — nothing to override.
            Err(falcon_db::DbError::NotFound { .. }) => None,
            Err(e) => return Err(WiringError::Database(e)),
        };
        // The mask override (adr/0038) follows the same precedence rule.
        let masks = match self.deps.repos.cameras.get_masks(base_cfg.id).await {
            Ok(masks) => masks,
            Err(falcon_db::DbError::NotFound { .. }) => None,
            Err(e) => return Err(WiringError::Database(e)),
        };
        let recording = match self.deps.repos.cameras.get_recording(base_cfg.id).await {
            Ok(recording) => recording,
            Err(falcon_db::DbError::NotFound { .. }) => None,
            Err(e @ falcon_db::DbError::InvalidRow { .. }) => {
                warn!(camera_id = %base_cfg.id, error = %e,
                    "unreadable recording settings override; keeping the config file's");
                None
            }
            Err(e) => return Err(WiringError::Database(e)),
        };
        let invalid = |reason: String| WiringError::InvalidCameraZones {
            camera: base_cfg.id,
            reason,
        };
        let mut cfg = base_cfg.clone();
        if let Some(zones) = zones {
            falcon_core::validate_camera_zones(&zones).map_err(|e| {
                invalid(
                    e.message
                        .as_ref()
                        .map_or_else(|| e.code.to_string(), std::string::ToString::to_string),
                )
            })?;
            cfg.zones = zones;
        }
        if let Some(masks) = masks {
            falcon_core::validate_camera_masks(&masks).map_err(|e| {
                invalid(
                    e.message
                        .as_ref()
                        .map_or_else(|| e.code.to_string(), std::string::ToString::to_string),
                )
            })?;
            cfg.masks = masks;
        }
        if let Some(recording) = recording {
            cfg.recording = recording;
        }
        Ok(cfg)
    }

    /// Teardown-then-rebuild — not in-place mutation (server/wiring.md): the
    /// old chain is cancelled and awaited, then a fresh chain is built from
    /// `cfg`. The rebuild is a recording boundary, not a data loss.
    pub(crate) async fn rebuild(&self, cfg: &CameraConfig) -> Result<(), WiringError> {
        self.stop(cfg.id).await;
        self.start(cfg).await
    }

    /// Rebuild a running camera from its stored **base** config — the zone
    /// mutations' hook: `start` re-reads `zones_json`, so the fresh chain
    /// picks up the new (or cleared) override. Returns whether a chain was
    /// running; a stopped camera is a no-op and the persisted zones apply at
    /// its next start.
    pub(crate) async fn rebuild_current(&self, id: CameraId) -> Result<bool, WiringError> {
        let base_cfg = self
            .chains
            .lock()
            .await
            .get(&id)
            .map(|chain| chain.base_cfg.clone());
        match base_cfg {
            Some(cfg) => {
                self.rebuild(&cfg).await?;
                Ok(true)
            }
            None => Ok(false),
        }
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
        // CV-side per-camera state (scheduler + audio analyzer maps, shared
        // `cv:camera:{id}` health entry) is forgotten with the chain
        // ([cv/pipeline] camera removal). A rebuild re-creates it lazily
        // from the fresh chain's first frames.
        self.deps.cv_cleanup.camera_removed(id);
        info!(camera_id = %id, "camera chain stopped");
        true
    }

    /// How many cameras have a running chain: the cameras this process owns
    /// (`/readyz`, adr/0017).
    pub(crate) async fn running_count(&self) -> usize {
        self.chains.lock().await.len()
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

/// The [`CameraLifecycle`] implementation handed to the API: maps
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

    async fn camera_zones_changed(&self, camera_id: CameraId) -> Result<(), CameraLifecycleError> {
        // Rebuild from the stored base config; `start` re-reads the
        // committed `zones_json`. A camera with no running chain is a no-op
        // — the persisted zones apply at its next start.
        self.registry
            .rebuild_current(camera_id)
            .await
            .map(|_| ())
            .map_err(|e| CameraLifecycleError(e.to_string()))
    }

    async fn camera_recording_changed(
        &self,
        camera_id: CameraId,
    ) -> Result<(), CameraLifecycleError> {
        // `start` re-reads the committed `recording_json`, so the rebuilt
        // chain's motion gate follows the new mode (adr/0043).
        self.registry
            .rebuild_current(camera_id)
            .await
            .map(|_| ())
            .map_err(|e| CameraLifecycleError(e.to_string()))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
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

    async fn registry_over(infra: &TestInfra, shutdown: &GracefulShutdown) -> Arc<CameraRegistry> {
        registry_with(infra, shutdown, None)
    }

    fn registry_with(
        infra: &TestInfra,
        shutdown: &GracefulShutdown,
        analysis: Option<Arc<crate::wiring::AnalysisRig>>,
    ) -> Arc<CameraRegistry> {
        CameraRegistry::new(CameraRegistryDeps {
            repos: infra.repos.clone(),
            media: infra.media.clone(),
            chunk_duration: std::time::Duration::from_secs(60),
            event_bus: infra.bus.clone(),
            hls_registry: HlsRegistry::new(),
            clock: WallClock::shared(),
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
        let registry = registry_over(&infra, &shutdown).await;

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
        let registry = registry_over(&infra, &shutdown).await;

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
        let registry = registry_over(&infra, &shutdown).await;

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
        let registry = registry_over(&infra, &shutdown).await;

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
        let registry = registry_over(&infra, &shutdown).await;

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

    fn zone(name: &str, sensitivity: Option<f32>) -> falcon_core::ZoneConfig {
        falcon_core::ZoneConfig {
            name: name.to_string(),
            polygon: vec![[0.1, 0.1], [0.9, 0.1], [0.9, 0.9], [0.1, 0.9]],
            sensitivity,
            ..falcon_core::ZoneConfig::default()
        }
    }

    /// S77 precedence rule (stream/recording.md): a `zones_json` override
    /// replaces the base config's zones; clearing it falls back to the base
    /// — never to a stale copy of the old override.
    #[tokio::test]
    async fn db_zone_override_wins_and_clearing_restores_config_zones() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;

        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "zoned"))
            .await
            .unwrap();
        let mut base = fast_camera(id, "zoned");
        base.zones = vec![zone("config-zone", None)];

        // No override: the base (config) zones stand.
        let effective = registry.config_with_zone_override(&base).await.unwrap();
        assert_eq!(effective.zones.len(), 1);
        assert_eq!(effective.zones[0].name, "config-zone");

        // Override set: DB zones win.
        infra
            .repos
            .cameras
            .set_zones(id, Some(vec![zone("db-zone", Some(0.05))]))
            .await
            .unwrap();
        let effective = registry.config_with_zone_override(&base).await.unwrap();
        assert_eq!(effective.zones.len(), 1);
        assert_eq!(effective.zones[0].name, "db-zone");
        assert_eq!(effective.zones[0].sensitivity, Some(0.05));

        // Cleared: back to the config zones.
        infra.repos.cameras.set_zones(id, None).await.unwrap();
        let effective = registry.config_with_zone_override(&base).await.unwrap();
        assert_eq!(effective.zones[0].name, "config-zone");
    }

    /// adr/0038: a `masks_json` override replaces the config masks, leaves
    /// the zones alone, and clearing it restores the config masks; an
    /// invalid one refuses the chain build.
    #[tokio::test]
    async fn db_mask_override_wins_and_clearing_restores_config_masks() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;
        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "masked"))
            .await
            .unwrap();
        let mask = |name: &str| falcon_core::MaskConfig {
            name: name.to_string(),
            polygon: vec![[0.1, 0.1], [0.9, 0.1], [0.9, 0.9]],
        };
        let mut base = fast_camera(id, "masked");
        base.zones = vec![zone("config-zone", None)];
        base.masks = vec![mask("config-mask")];

        let effective = registry.config_with_zone_override(&base).await.unwrap();
        assert_eq!(effective.masks, vec![mask("config-mask")]);

        let cameras = &infra.repos.cameras;
        cameras
            .set_masks(id, Some(vec![mask("db-mask")]))
            .await
            .unwrap();
        let effective = registry.config_with_zone_override(&base).await.unwrap();
        assert_eq!(effective.masks, vec![mask("db-mask")]);
        assert_eq!(effective.zones[0].name, "config-zone");

        cameras.set_masks(id, None).await.unwrap();
        let effective = registry.config_with_zone_override(&base).await.unwrap();
        assert_eq!(effective.masks, vec![mask("config-mask")]);

        let broken = falcon_core::MaskConfig {
            name: "line".into(),
            polygon: vec![[0.0, 0.0], [1.0, 1.0]],
        };
        cameras.set_masks(id, Some(vec![broken])).await.unwrap();
        assert!(matches!(
            registry.config_with_zone_override(&base).await.unwrap_err(),
            WiringError::InvalidCameraZones { .. }
        ));
    }

    /// The `recording_json` override replaces the config file's recording
    /// settings for the chain (so the motion gate follows its mode), and
    /// clearing it restores them.
    #[tokio::test]
    async fn db_recording_override_wins_and_clearing_restores_config() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = falcon_core::GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;
        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "scheduled"))
            .await
            .unwrap();
        let base = fast_camera(id, "scheduled");
        let events = falcon_core::RecordingSettings {
            mode: falcon_core::RecordingMode::Events,
            ..falcon_core::RecordingSettings::default()
        };

        let cameras = &infra.repos.cameras;
        cameras
            .set_recording(id, Some(events.clone()))
            .await
            .unwrap();
        let effective = registry.config_with_zone_override(&base).await.unwrap();
        assert_eq!(effective.recording, events);

        cameras.set_recording(id, None).await.unwrap();
        let effective = registry.config_with_zone_override(&base).await.unwrap();
        assert_eq!(effective.recording, base.recording);
    }

    /// An out-of-band `zones_json` override that fails the config loader's
    /// zone validation aborts the chain build loudly — a zone that could
    /// never fire must not silently never record.
    #[tokio::test]
    async fn invalid_db_zone_override_refuses_chain_start() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;

        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "bad-zones"))
            .await
            .unwrap();
        // A two-vertex "polygon" would be refused at config load; the repo
        // stores what it is given (validation is the mutations' contract).
        infra
            .repos
            .cameras
            .set_zones(
                id,
                Some(vec![falcon_core::ZoneConfig {
                    name: "line".into(),
                    polygon: vec![[0.0, 0.0], [1.0, 1.0]],
                    sensitivity: None,
                    ..falcon_core::ZoneConfig::default()
                }]),
            )
            .await
            .unwrap();

        let err = registry
            .start(&fast_camera(id, "bad-zones"))
            .await
            .expect_err("invalid override must refuse the chain");
        assert!(
            matches!(err, WiringError::InvalidCameraZones { .. }),
            "{err}"
        );
        assert!(!registry.is_running(id).await);
        assert!(!shutdown.is_shutting_down());
    }

    /// S77: `rebuild_current` (the `camera_zones_changed` hook) rebuilds a
    /// RUNNING camera so a zone write takes effect without a restart — a
    /// recording boundary, like `updateCamera` — and no-ops for a camera
    /// with no chain.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn zone_change_rebuilds_the_running_camera() {
        let infra = TestInfra::new().await.unwrap();
        let shutdown = GracefulShutdown::new();
        let registry = registry_over(&infra, &shutdown).await;

        let id = CameraId::new();
        infra
            .insert_camera_row(&testkit::camera_row(id, "live-zoned"))
            .await
            .unwrap();
        registry
            .start(&fast_camera(id, "live-zoned"))
            .await
            .unwrap();
        wait_for_segments(&infra, id, 2).await;

        // The mutation's write path: persist the override, then the hook.
        infra
            .repos
            .cameras
            .set_zones(id, Some(vec![zone("driveway", Some(0.03))]))
            .await
            .unwrap();
        assert!(
            registry.rebuild_current(id).await.unwrap(),
            "a running camera was rebuilt"
        );
        assert!(registry.is_running(id).await);

        // The rebuild is a recording boundary: a fresh recording row opens.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let recordings = infra
                .repos
                .recordings
                .list_for_camera(id, 50, 0)
                .await
                .unwrap();
            if recordings.len() >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no new recording opened after the zone rebuild"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!shutdown.is_shutting_down());
        registry.stop(id).await;

        // No chain: the hook is a no-op (zones apply at the next start).
        assert!(!registry.rebuild_current(id).await.unwrap());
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
        assert_eq!(
            cfg.recording,
            falcon_core::RecordingSettings::keep_forever(),
            "runtime cameras record continuously and keep forever"
        );
        assert!(
            cfg.substream_url.is_none(),
            "a runtime camera is analysed on its main-stream keyframes"
        );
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
        let rig = Arc::new(crate::wiring::test_rig(
            Arc::new(NoDetector),
            &infra.repos,
            &infra.bus,
        ));
        let registry = registry_with(&infra, &shutdown, Some(rig));
        infra
            .insert_camera_row(&testkit::camera_row(cfg.id, &cfg.name))
            .await
            .unwrap();
        let component = format!("cv:camera:{}", cfg.id);
        let mut events = infra.bus.subscribe();
        registry.start(cfg).await.unwrap();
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
