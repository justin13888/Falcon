//! Starting one camera's chain: ingest, recording, live and analysis.

use std::sync::Arc;

use falcon_core::{CameraConfig, HealthSignal};
use falcon_ingest::{KeyframeBroadcaster, build_camera_ingest, build_substream_ingest};
use falcon_live::HlsAssembler;
use falcon_media::{Mp4SegmentMuxer, VideoCodec};
use falcon_record::{CameraSupervisor, Recorder, RecorderConfig, SupervisorConfig};
use falcon_vision::{KeyframeCodec, SchedulerKeyframe};
use futures::StreamExt as _;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, info};

use super::{CameraChain, CameraRegistry, KEYFRAME_RING_CAPACITY};
use crate::live_path::LivePath;
use crate::wiring::{AnalysisSource, WiringError, analysis_source, camera_motion};

impl CameraRegistry {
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
