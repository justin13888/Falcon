//! Motion-gate wiring: per-camera gate selection, the ONVIF motion source,
//! and the directory bridging the scheduler's decoded keyframes to the
//! gates; plus the per-camera cleanup hooks the camera registry fires.

use std::sync::Arc;

use falcon_core::CameraConfig;
use falcon_media::{AlwaysRecord, MotionGate, VideoCodec};
use falcon_vision::{AnalysisCapability, LumaDeltaConfig, LumaDeltaGate};

/// Select a camera's motion gate from its recording settings (adr/0044,
/// [server/wiring](../../docs/server/wiring.md) matrix): a camera whose
/// mode, or any schedule window's mode, is `motion` gets the production
/// `LumaDeltaGate` built from its `motion_*` thresholds; any other the
/// neutral `AlwaysRecord`. The gate never drops a frame: its verdict only
/// marks the chunk as having motion, which retention reads. `PayloadDeltaGate` is a
/// dev/test stand-in and is never selected here. Pure so it is unit-testable
/// without standing up the whole camera chain.
///
/// The second element is the same luma gate as a concrete handle for the
/// decoded-keyframe feed ([`MotionGateDirectory`]); `None` for
/// `AlwaysRecord`, which consumes no frames.
///
/// `analysis` is the keyframe decoder's codec capability
/// ([`analysis_capability_from_decoder`]): the gate uses it to fail open on
/// the first frame of a stream whose codec the backend cannot decode at all
/// — the camera's codec is only known post-connect, so the check lives in
/// the gate, not here ([stream/recording] D11).
/// What [`select_motion_gate`] built for one camera: the gate the recorder
/// consults, plus the pieces the composition root has to keep wiring.
pub(crate) struct SelectedMotion {
    /// The gate handed to the `Recorder`.
    pub(crate) gate: Arc<dyn MotionGate>,
    /// Present when a visual gate exists, for registration in
    /// [`MotionGateDirectory`]'s decoded-keyframe feed.
    pub(crate) luma: Option<Arc<LumaDeltaGate>>,
    /// Present when `cameras.*.onvif_events` is on, for the pull-point
    /// driver to deliver into.
    pub(crate) onvif: Option<Arc<falcon_vision::OnvifMotionGate>>,
}

pub(crate) fn select_motion_gate(
    cfg: &CameraConfig,
    analysis: &AnalysisCapability,
) -> SelectedMotion {
    let cooldown = std::time::Duration::from_secs_f64(cfg.motion_cooldown_seconds);
    let onvif = cfg
        .onvif_events
        .then(|| Arc::new(falcon_vision::OnvifMotionGate::new(cfg.id, cooldown)));

    let luma = cfg.recording.uses_motion().then(|| {
        Arc::new(
            LumaDeltaGate::new(
                cfg.id,
                LumaDeltaConfig {
                    sensitivity: cfg.motion_sensitivity,
                    luma_threshold: cfg.motion_luma_threshold,
                    cooldown,
                    zones: resolve_motion_zones(cfg),
                },
            )
            .with_analysis_capability(analysis.clone()),
        )
    });

    // Four combinations, and the interesting one is the first: with both
    // sensors the visual gate leads and the device covers for it if its
    // codec turns out to be undecodable ([stream/recording] D11) — which is
    // only knowable after connect, so the handover is a runtime property of
    // the composite rather than a choice made here.
    let gate: Arc<dyn MotionGate> = match (&luma, &onvif) {
        (Some(luma), Some(onvif)) => Arc::new(falcon_vision::OnvifBackedGate::new(
            luma.clone(),
            onvif.clone(),
        )),
        (Some(luma), None) => luma.clone(),
        (None, Some(onvif)) => onvif.clone(),
        (None, None) => Arc::new(AlwaysRecord),
    };

    SelectedMotion { gate, luma, onvif }
}

/// Delivers a pull-point subscription's motion into a camera's visual gate
/// as the same one-way force-open a qualifying sound event uses
/// ([cv/audio] "Audio-triggered recording").
///
/// Only the start edge is acted on. The device saying "motion ended" must
/// never *close* a gate that Falcon's own analysis is still holding open —
/// the override is one-way by construction, and two sensors disagreeing has
/// to resolve toward recording.
pub(crate) struct LumaForceOpen {
    gate: Arc<LumaDeltaGate>,
    cooldown: std::time::Duration,
}

impl falcon_vision::OnvifMotionSink for LumaForceOpen {
    fn motion(&self, active: bool, at: jiff::Timestamp) {
        if active {
            self.gate.force_open(at, self.cooldown);
        }
    }

    // The visual gate is in charge while it works, so the feed's health is
    // not its problem: the companion `OnvifMotionGate` in the fanout is the
    // one that has to fail open, and it does.
    fn feed_lost(&self) {}
    fn feed_restored(&self) {}
}

/// Everything motion-shaped one camera chain wires. The analyzer reads
/// `device` and the pull-point driver delivers into `onvif_sink`, which
/// holds that same `device` (adr/0035): built here together, so the chain
/// cannot hand its analyzer a device the driver never feeds.
pub(crate) struct CameraMotion {
    pub(crate) selected: SelectedMotion,
    /// The analysis trigger, for an analysed camera whose motion source
    /// reads the device.
    pub(crate) device: Option<Arc<falcon_vision::DeviceMotion>>,
    /// Where the camera's pull-point notifications go, when it opted in.
    pub(crate) onvif_sink: Option<Arc<dyn falcon_vision::OnvifMotionSink>>,
}

impl CameraMotion {
    /// The pull-point driver delivering into [`Self::onvif_sink`].
    pub(crate) fn onvif_source(
        &self,
        cfg: &CameraConfig,
    ) -> Option<falcon_vision::OnvifMotionSource> {
        build_onvif_motion_source(cfg, self.onvif_sink.clone()?)
    }
}

/// Build one camera's [`CameraMotion`]; `analysed` says whether the
/// chain runs an analyzer for it.
pub(crate) fn camera_motion(
    cfg: &CameraConfig,
    capability: &AnalysisCapability,
    analysed: bool,
) -> CameraMotion {
    let selected = select_motion_gate(cfg, capability);
    let device = if analysed {
        super::wire_analysis::device_motion(cfg)
    } else {
        None
    };
    let onvif_sink = onvif_motion_sink(cfg, &selected, device.clone());
    CameraMotion {
        selected,
        device,
        onvif_sink,
    }
}

/// Build the ONVIF client for one camera's pull-point driver delivering
/// into `sink`, or `None` when the camera has no ONVIF endpoint.
pub(crate) fn build_onvif_motion_source(
    cfg: &CameraConfig,
    sink: Arc<dyn falcon_vision::OnvifMotionSink>,
) -> Option<falcon_vision::OnvifMotionSource> {
    let url = cfg.onvif_url.clone()?;
    let mut client = falcon_ingest::OnvifClient::new(url);
    if let (Some(username), Some(password)) = (&cfg.username, &cfg.password) {
        client = client.with_password(username.clone(), password.clone());
    } else if let (Some(username), Some(password_env)) = (&cfg.username, &cfg.password_env) {
        client = client.with_credentials(username.clone(), password_env.clone());
    }
    Some(falcon_vision::OnvifMotionSource::new(cfg.id, client, sink))
}

/// Where one camera's pull-point notifications go, or `None` when it has
/// not opted in. One subscription serves every consumer: the notification
/// forces the visual gate open when there is one, updates the device-backed
/// gate that takes over if the visual one goes blind, and drives the
/// analysis trigger when there is one.
pub(crate) fn onvif_motion_sink(
    cfg: &CameraConfig,
    selected: &SelectedMotion,
    analysis: Option<Arc<falcon_vision::DeviceMotion>>,
) -> Option<Arc<dyn falcon_vision::OnvifMotionSink>> {
    let onvif_gate: Arc<dyn falcon_vision::OnvifMotionSink> = selected.onvif.clone()?;
    let mut sinks: Vec<Arc<dyn falcon_vision::OnvifMotionSink>> = Vec::new();
    if let Some(luma) = &selected.luma {
        sinks.push(Arc::new(LumaForceOpen {
            gate: luma.clone(),
            cooldown: std::time::Duration::from_secs_f64(cfg.motion_cooldown_seconds),
        }));
    }
    sinks.push(onvif_gate);
    if let Some(analysis) = analysis {
        sinks.push(analysis);
    }
    if sinks.len() == 1 {
        sinks.pop()
    } else {
        Some(Arc::new(falcon_vision::OnvifMotionFanout::new(sinks)))
    }
}

/// Map the keyframe decoder's codec capability
/// (`KeyframeDecoder::supports`, cv/pipeline.md "Codec capability" / D7)
/// into the stream-side vocabulary the motion gates consult
/// ([stream/recording] D11 fail-open latch). The match is exhaustive both
/// ways: a new stream codec is a compile error here, never a codec the gate
/// silently believes analyzable.
pub(crate) fn analysis_capability_from_decoder(
    decoder: &Arc<dyn falcon_vision::KeyframeDecoder>,
) -> AnalysisCapability {
    let codecs = [VideoCodec::H264, VideoCodec::H265]
        .into_iter()
        .filter(|codec| {
            decoder.supports(match codec {
                VideoCodec::H264 => falcon_vision::KeyframeCodec::H264,
                VideoCodec::H265 => falcon_vision::KeyframeCodec::H265,
            })
        })
        .collect();
    AnalysisCapability {
        backend: decoder.name().to_owned(),
        codecs,
    }
}

/// Map `cameras.<label>.zones` to the gate's zone list, resolving each
/// zone's inherited sensitivity: a zone without an explicit `sensitivity`
/// uses the camera's `motion_sensitivity`
/// ([configuration](../../docs/configuration.md) `zones[].sensitivity`,
/// [stream/recording] "Per-camera polygon zones"). Geometry and range
/// validation (and the empty-mask rasterization rule) already ran at config
/// load. Pure, like [`select_motion_gate`], for unit testing.
pub(super) fn resolve_motion_zones(cfg: &CameraConfig) -> Vec<falcon_vision::MotionZone> {
    cfg.zones
        .iter()
        .map(|z| falcon_vision::MotionZone {
            name: z.name.clone(),
            sensitivity: z.sensitivity.unwrap_or(cfg.motion_sensitivity),
            polygon: z.polygon.clone(),
        })
        .collect()
}

/// Live map from camera to its `LumaDeltaGate`, bridging the CV scheduler's
/// decoded-keyframe feed ([`falcon_vision::DecodedKeyframeSink`]) to the per-camera
/// gates the recorders consult ([stream/recording] D8,
/// [stream/keyframes] "Two consumers"). The camera registry inserts a gate
/// when it starts a chain using motion mode and removes it on stop, so
/// runtime add/rebuild/remove keep the feed correct.
#[derive(Debug, Default)]
pub(crate) struct MotionGateDirectory {
    gates:
        parking_lot::RwLock<std::collections::HashMap<falcon_core::CameraId, Arc<LumaDeltaGate>>>,
}

impl MotionGateDirectory {
    pub(crate) fn insert(&self, camera_id: falcon_core::CameraId, gate: Arc<LumaDeltaGate>) {
        self.gates.write().insert(camera_id, gate);
    }

    pub(crate) fn remove(&self, camera_id: falcon_core::CameraId) {
        self.gates.write().remove(&camera_id);
    }
}

impl falcon_vision::DecodedKeyframeSink for MotionGateDirectory {
    fn keyframe_decoded(
        &self,
        camera_id: falcon_core::CameraId,
        pts: std::time::Duration,
        image: &image::DynamicImage,
    ) {
        let gate = self.gates.read().get(&camera_id).cloned();
        if let Some(gate) = gate {
            gate.observe_keyframe(pts, image);
        }
    }
}

/// The audio analyzer's one-way gate-open signal (cv/audio.md
/// "Audio-triggered recording") rides the same directory: a qualifying
/// sound event forces the camera's `LumaDeltaGate` open for the cooldown.
/// A camera with no registered gate — no motion mode, i.e.
/// `AlwaysRecord` — already marks every chunk as motion, so the no-op is
/// correct, not a loss.
impl falcon_vision::RecordingTrigger for MotionGateDirectory {
    fn force_open(
        &self,
        camera_id: falcon_core::CameraId,
        at: jiff::Timestamp,
        cooldown: std::time::Duration,
    ) {
        let gate = self.gates.read().get(&camera_id).cloned();
        if let Some(gate) = gate {
            gate.force_open(at, cooldown);
        }
    }
}

/// Late-bound per-camera cleanup hooks: the camera registry calls
/// [`camera_removed`](Self::camera_removed) on every chain stop/rebuild, and
/// the composition root registers the CV-side teardown — the detection
/// scheduler's and audio analyzer's `forget_camera`, plus the shared
/// `cv:camera:{id}` health-registry entry drop — after those components are
/// built (they come to life after the registry does). Hooks run in
/// registration order.
#[derive(Default)]
pub(crate) struct CameraCleanupHooks {
    #[allow(clippy::type_complexity)]
    hooks: parking_lot::Mutex<Vec<Box<dyn Fn(falcon_core::CameraId) + Send + Sync>>>,
}

impl CameraCleanupHooks {
    pub(crate) fn register(&self, hook: impl Fn(falcon_core::CameraId) + Send + Sync + 'static) {
        self.hooks.lock().push(Box::new(hook));
    }

    pub(crate) fn camera_removed(&self, camera_id: falcon_core::CameraId) {
        for hook in self.hooks.lock().iter() {
            hook(camera_id);
        }
    }
}

impl std::fmt::Debug for CameraCleanupHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraCleanupHooks")
            .field("hooks", &self.hooks.lock().len())
            .finish()
    }
}
