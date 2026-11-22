//! Build the dependency graph and run the server until shutdown.

use std::sync::Arc;

use axum::Router;
use eyre::Context as _;
use falcon_api::{
    ApiState, NoAuthVerifier, OidcVerifier, OpsState, TokenVerifier, api_router, build_schema,
    cors_layer, ops_router, readiness_probe, resolve_client_ip, track_http_metrics,
};
use falcon_core::{
    AudioConfig, BroadcastEventBus, CameraConfig, DecodeBackend, DetectionConfig, EventBus,
    FaceConfig, FalconConfig, GracefulShutdown, MetricsHandle, ObservabilityGuard, ServerConfig,
    StorageBackendConfig, WallClock, await_with_timeout, spawn_supervised, spawn_supervised_unit,
};
use falcon_cv::{
    AnalyzerAudioFrame, ArcFaceConfig, AudioAnalyzer, AudioAnalyzerConfig, AudioClass,
    AudioClassifier, AudioStreamSpec, CosineFaceMatcher, CvError, DecodeBackendSelection,
    DetectionScheduler, FaceDetector, FaceEmbedder, FaceMatcher, G711Law, ModelStore,
    ObjectDetector, OrtArcFaceEmbedder, OrtRetinaFaceDetector, OrtYamnetClassifier,
    OrtYoloDetector, RetinaFaceConfig, RuntimeNvdecProbe, SchedulerConfig, SchedulerKeyframe,
    StubAudioClassifier, StubFaceDetector, StubFaceEmbedder, StubObjectDetector, YamnetConfig,
    YoloConfig, ensure_ort_runtime, select_decode_backend,
};
use falcon_db::{
    DbError, Pool, Repositories, SystemEventRepo, SystemEventRow, SystemEventSeverity,
};
use falcon_storage::{
    ChaCha20Encryption, DiskMonitor, EncryptedStorage, OpendalStorage, RedundantStorage, Storage,
    StorageError, build_key_vault,
};
use falcon_stream::{
    AlwaysRecord, AnalysisCapability, CameraIngest, CameraRetention, HlsRegistry, LumaDeltaConfig,
    LumaDeltaGate, MotionGate, RetentionConfig, RetentionSweeper, RetinaCameraIngest,
    SyntheticCameraIngest, VideoCodec,
};
use futures::StreamExt as _;
use tower_http::trace::TraceLayer;
use tracing::{info, instrument, warn};
use url::Url;

use crate::signal;

/// Errors raised while assembling the server's runtime dependency graph
/// (storage backends, database). These are honest wiring failures — not the
/// config-file read errors that [`falcon_core::ConfigError::Read`] models.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WiringError {
    #[error("failed to build storage backend: {0}")]
    Storage(#[from] StorageError),
    #[error("failed to initialise database: {0}")]
    Database(#[from] DbError),
    #[error("{0}")]
    PublicOrigin(String),
    #[error(
        "unsupported camera URL scheme `{0}` reached wiring; config validation accepts only \
         rtsp:// and synthetic:// (configuration.md `[cameras.<label>]`)"
    )]
    UnsupportedCameraScheme(String),
    #[error("camera {0} already has a running chain")]
    CameraAlreadyRunning(falcon_core::CameraId),
    #[error("camera row carries an unparsable URL `{url}`: {reason}")]
    InvalidCameraUrl { url: String, reason: String },
    #[error(
        "camera {camera} carries an invalid zones_json override: {reason}. The zone mutations \
         validate before writing (api/graphql.md), so this row was edited out of band; clear \
         cameras.zones_json or fix it"
    )]
    InvalidCameraZones {
        camera: falcon_core::CameraId,
        reason: String,
    },
}

/// Resolve the externally reachable origin used to materialize absolute URLs
/// (HLS playlist `liveStream` query, share links).
///
/// An explicit `server.public_origin` always wins. Otherwise we fall back to
/// `http://{server.bind}` — but only for concrete loopback/routable binds. A
/// wildcard bind (`0.0.0.0` / `[::]`) has no client-usable host, so rather than
/// silently emitting `http://0.0.0.0:3000/…` URLs that no client can reach, we
/// fail startup with an actionable error naming `server.public_origin`
/// ([server/wiring](../../docs/server/wiring.md) Design).
fn resolve_public_origin(server: &ServerConfig) -> Result<Url, WiringError> {
    if let Some(origin) = &server.public_origin {
        return Ok(origin.clone());
    }
    if let Ok(addr) = server.bind.parse::<std::net::SocketAddr>()
        && addr.ip().is_unspecified()
    {
        return Err(WiringError::PublicOrigin(format!(
            "server.public_origin is unset and server.bind = `{}` is a wildcard address \
             (0.0.0.0 / [::]); the http://{{bind}} fallback would be unusable by clients. \
             Set server.public_origin to the externally reachable origin.",
            server.bind
        )));
    }
    Url::parse(&format!("http://{}", server.bind)).map_err(|e| {
        WiringError::PublicOrigin(format!(
            "server.public_origin is unset and the fallback `http://{}` is not a valid URL: {e}. \
             Set server.public_origin explicitly.",
            server.bind
        ))
    })
}

/// Interval between periodic face-matcher index refreshes — the safety net for
/// out-of-band enrollment DB edits (direct SQL, backup restores) that bypass
/// the GraphQL mutations (cv/face.md Design, [server/wiring] matrix). The
/// mutation-triggered refresh keeps the common enroll/delete path fresh within
/// milliseconds; this bound caps staleness for everything else.
const FACE_MATCHER_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Interval between disk free-space samples for the `disk-monitor` task
/// ([storage/interface] disk monitoring). Frequent enough to catch a filling
/// disk well before the retention sweep cadence matters; cheap (one statvfs
/// per filesystem root).
const DISK_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Interval between `falcon_db_pool_connections` gauge samples for the
/// `db-pool-metrics` task ([core/observability] catalog). Two atomic reads;
/// cadence matches the other samplers.
const DB_POOL_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Capacity of the hand-off channel between the per-camera keyframe
/// forwarders and the CV scheduler. Deliberately small: the real buffering is
/// each camera's own broadcast ring ([stream/keyframes]), and a full channel
/// backpressures the forwarder so lag lands on the *lagging camera's* ring —
/// preserving per-camera loss accounting (`cv:keyframes:{id}`).
const CV_KEYFRAME_QUEUE_CAPACITY: usize = 16;

/// Capacity of the hand-off channel between the per-camera audio tees and
/// the audio analyzer ([server/wiring] pinned constants). Sized for a few
/// seconds of coded audio frames across the camera set (~50 AAC access
/// units/s/camera); the tee's `try_send` drops on overflow, so a stalled
/// analyzer costs analysis latency, never recording throughput
/// (cv/audio.md D3).
const AUDIO_FRAME_QUEUE_CAPACITY: usize = 256;

/// Select a camera's motion gate from its `cameras.*.motion_gating` flag
/// ([stream/recording](../../docs/stream/recording.md) Design,
/// [server/wiring](../../docs/server/wiring.md) matrix): `true` selects the
/// production `LumaDeltaGate` built from the camera's `motion_*` thresholds,
/// `false` the neutral `AlwaysRecord` (continuous recording — a legitimate
/// production configuration, not a degraded mode). `PayloadDeltaGate` is a
/// dev/test stand-in and is never selected here. Pure so it is unit-testable
/// without standing up the whole camera chain.
///
/// The second element is the same luma gate as a concrete handle for the
/// decoded-keyframe feed ([`MotionGateDirectory`]); `None` for
/// `AlwaysRecord`, which consumes no frames.
///
/// `analysis` is the step-7a decode backend's codec capability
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
    pub(crate) onvif: Option<Arc<falcon_stream::OnvifMotionGate>>,
}

pub(crate) fn select_motion_gate(
    cfg: &CameraConfig,
    analysis: &AnalysisCapability,
) -> SelectedMotion {
    let cooldown = std::time::Duration::from_secs_f64(cfg.motion_cooldown_seconds);
    let onvif = cfg
        .onvif_events
        .then(|| Arc::new(falcon_stream::OnvifMotionGate::new(cfg.id, cooldown)));

    let luma = cfg.motion_gating.then(|| {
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
        (Some(luma), Some(onvif)) => Arc::new(falcon_stream::OnvifBackedGate::new(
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

impl falcon_stream::OnvifMotionSink for LumaForceOpen {
    fn motion(&self, active: bool) {
        if active {
            self.gate.force_open(self.cooldown);
        }
    }

    // The visual gate is in charge while it works, so the feed's health is
    // not its problem: the companion `OnvifMotionGate` in the fanout is the
    // one that has to fail open, and it does.
    fn feed_lost(&self) {}
    fn feed_restored(&self) {}
}

/// Build the ONVIF client and sink for one camera's pull-point driver, or
/// `None` when the camera has not opted in.
///
/// The sink fans out when both sensors exist: the notification forces the
/// visual gate open *and* updates the device-backed gate that will take over
/// if the visual one goes blind.
pub(crate) fn build_onvif_motion_source(
    cfg: &CameraConfig,
    selected: &SelectedMotion,
) -> Option<falcon_stream::OnvifMotionSource> {
    let onvif_gate = selected.onvif.clone()?;
    let url = cfg.onvif_url.clone()?;
    let mut client = falcon_stream::OnvifClient::new(url);
    if let (Some(username), Some(password_env)) = (&cfg.username, &cfg.password_env) {
        client = client.with_credentials(username.clone(), password_env.clone());
    }

    let sink: Arc<dyn falcon_stream::OnvifMotionSink> = match &selected.luma {
        Some(luma) => Arc::new(falcon_stream::OnvifMotionFanout::new(vec![
            Arc::new(LumaForceOpen {
                gate: luma.clone(),
                cooldown: std::time::Duration::from_secs_f64(cfg.motion_cooldown_seconds),
            }),
            onvif_gate,
        ])),
        None => onvif_gate,
    };
    Some(falcon_stream::OnvifMotionSource::new(cfg.id, client, sink))
}

/// Map the selected decode backend's codec capability
/// (`KeyframeDecoder::supports`, cv/pipeline.md "Codec capability" / D7)
/// into the stream-side vocabulary the motion gates consult
/// ([stream/recording] D11 fail-open latch). The match is exhaustive both
/// ways: a new stream codec is a compile error here, never a codec the gate
/// silently believes analyzable.
pub(crate) fn analysis_capability_from_decoder(
    decoder: &Arc<dyn falcon_cv::KeyframeDecoder>,
) -> AnalysisCapability {
    let codecs = [VideoCodec::H264, VideoCodec::H265]
        .into_iter()
        .filter(|codec| {
            decoder.supports(match codec {
                VideoCodec::H264 => falcon_cv::KeyframeCodec::H264,
                VideoCodec::H265 => falcon_cv::KeyframeCodec::H265,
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
fn resolve_motion_zones(cfg: &CameraConfig) -> Vec<falcon_stream::MotionZone> {
    cfg.zones
        .iter()
        .map(|z| falcon_stream::MotionZone {
            name: z.name.clone(),
            sensitivity: z.sensitivity.unwrap_or(cfg.motion_sensitivity),
            polygon: z.polygon.clone(),
        })
        .collect()
}

/// Live map from camera to its `LumaDeltaGate`, bridging the CV scheduler's
/// decoded-keyframe feed (falcon-cv's [`falcon_cv::DecodedKeyframeSink`],
/// which deliberately knows nothing of `falcon-stream`) to the per-camera
/// gates the recorders consult ([stream/recording] D8,
/// [stream/keyframes] "Two consumers"). The camera registry inserts a gate
/// when it starts a `motion_gating = true` chain and removes it on stop, so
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

impl falcon_cv::DecodedKeyframeSink for MotionGateDirectory {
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
/// A camera with no registered gate — `motion_gating = false`, i.e.
/// `AlwaysRecord` — is already recording unconditionally, so the no-op is
/// correct, not a loss.
impl falcon_cv::RecordingTrigger for MotionGateDirectory {
    fn force_open(&self, camera_id: falcon_core::CameraId, cooldown: std::time::Duration) {
        let gate = self.gates.read().get(&camera_id).cloned();
        if let Some(gate) = gate {
            gate.force_open(cooldown);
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

/// Which ingest implementation a camera's URL selects
/// ([server/wiring](../../docs/server/wiring.md) matrix). Pure so the scheme
/// dispatch is unit-testable without opening any connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IngestKind {
    /// Production RTSP ingest (`rtsp://`).
    Retina,
    /// Synthetic test-pattern ingest, selected only by an explicit
    /// `synthetic://` URL (dev/test/bench configs).
    Synthetic,
}

fn select_ingest_kind(url: &Url) -> Result<IngestKind, WiringError> {
    match url.scheme() {
        "rtsp" => Ok(IngestKind::Retina),
        "synthetic" => Ok(IngestKind::Synthetic),
        other => Err(WiringError::UnsupportedCameraScheme(other.to_owned())),
    }
}

/// Cadence of a `synthetic://` camera. Without parameters: keyframe every 30
/// frames at a frame interval of `segment_duration / 30`, i.e. exactly one
/// keyframe (and one segment cut) per target segment duration. `?fps=`
/// overrides the frame interval to `1/fps`; `?keyframe_every=` overrides the
/// keyframe cadence. Both were range-checked at config load
/// (configuration.md `[cameras.<label>]`), so unparsable values here keep the
/// defaults defensively.
fn synthetic_cadence(cam_cfg: &CameraConfig) -> (u32, std::time::Duration) {
    let mut keyframe_every = 30u32;
    let mut frame_interval =
        std::time::Duration::from_secs_f64(f64::from(cam_cfg.segment_duration_seconds) / 30.0);
    for (key, value) in cam_cfg.url.query_pairs() {
        match (key.as_ref(), value.parse::<u32>()) {
            ("fps", Ok(fps)) if fps > 0 => {
                frame_interval = std::time::Duration::from_secs_f64(1.0 / f64::from(fps));
            }
            ("keyframe_every", Ok(n)) if n > 0 => keyframe_every = n,
            _ => {}
        }
    }
    (keyframe_every, frame_interval)
}

/// The concrete ingest [`construct_camera_ingest`] built — kept typed (not
/// yet erased to `dyn CameraIngest`) so tests can assert the wiring reached
/// the constructed value (e.g. the audio flag on the Retina ingest) rather
/// than merely observing that dispatch compiled.
pub(crate) enum BuiltCameraIngest {
    Retina(RetinaCameraIngest),
    Synthetic(SyntheticCameraIngest),
}

/// Build the camera's ingest per the selection matrix. `rtsp://` cameras get
/// the production `RetinaCameraIngest`; `synthetic://` cameras get the
/// `SyntheticCameraIngest` with [`synthetic_cadence`]; anything else is a
/// defensive error (unreachable past config validation). `audio_enabled`
/// wires `audio.enabled` to `RetinaCameraIngest::with_audio`
/// ([stream/ingest] "Audio demux"): with the subsystem off (the default) no
/// audio stream is ever SETUP — ingest audio stays off end to end.
pub(crate) fn construct_camera_ingest(
    cam_cfg: &CameraConfig,
    ingest_cfg: &falcon_core::IngestConfig,
    audio_enabled: bool,
) -> Result<BuiltCameraIngest, WiringError> {
    Ok(match select_ingest_kind(&cam_cfg.url)? {
        IngestKind::Retina => BuiltCameraIngest::Retina(
            RetinaCameraIngest::new(cam_cfg.id, cam_cfg)
                .with_ingest_config(ingest_cfg.clone())
                .with_audio(audio_enabled),
        ),
        IngestKind::Synthetic => {
            let (keyframe_every, frame_interval) = synthetic_cadence(cam_cfg);
            BuiltCameraIngest::Synthetic(
                SyntheticCameraIngest::new(cam_cfg.id)
                    .with_keyframe_every(keyframe_every)
                    .with_frame_interval(frame_interval),
            )
        }
    })
}

/// [`construct_camera_ingest`], type-erased for the supervised chain.
pub(crate) fn build_camera_ingest(
    cam_cfg: &CameraConfig,
    ingest_cfg: &falcon_core::IngestConfig,
    audio_enabled: bool,
) -> Result<Arc<dyn CameraIngest>, WiringError> {
    Ok(
        match construct_camera_ingest(cam_cfg, ingest_cfg, audio_enabled)? {
            BuiltCameraIngest::Retina(ingest) => Arc::new(ingest),
            BuiltCameraIngest::Synthetic(ingest) => Arc::new(ingest),
        },
    )
}

/// Resolve the object detector per the [server/wiring] implementation-selection
/// matrix (Object detector row). `detection.model_path` is run through
/// [`ModelStore::ensure`] ([cv/models](../../docs/cv/models.md)), verifying
/// `detection.model_sha256` when it is set:
///
/// - **file present (and, if a hash is configured, verified)** → the production
///   [`OrtYoloDetector`];
/// - **file absent** (`CvError::ModelNotFound`) → [`StubObjectDetector`] with an
///   empty canned list and a prominent startup `warn!` that object detection is
///   inert, naming the missing path (cv/detection.md `StubObjectDetector`);
/// - **integrity failure** (`CvError::IntegrityFailed`) or any other error →
///   propagated so startup aborts (fail closed, cv/models.md D2).
///
/// The detector's own confidence threshold mirrors the scheduler's
/// `detection.confidence_threshold` so postprocessing does not carry candidates
/// the scheduler would only drop again (cv/detection.md D5).
async fn select_object_detector(
    detection: &DetectionConfig,
) -> Result<Arc<dyn ObjectDetector>, CvError> {
    match ModelStore::ensure(&detection.model_path, detection.model_sha256.as_deref()).await {
        Ok(handle) => {
            // Preflight before the first ORT call: `ort` is `load-dynamic`
            // and *panics* when libonnxruntime is absent, which under
            // `panic = "abort"` kills the process instead of failing here.
            ensure_ort_runtime()?;
            let detector = OrtYoloDetector::load(
                &handle,
                YoloConfig {
                    confidence_threshold: detection.confidence_threshold,
                    ..YoloConfig::default()
                },
            )?;
            info!(
                model = %handle.path.display(),
                sha256 = %handle.sha256,
                size = handle.size,
                "object detection: OrtYoloDetector loaded"
            );
            Ok(Arc::new(detector))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "OBJECT DETECTION DISABLED: detection.model_path does not exist, falling back to \
                 an inert StubObjectDetector — no detection events will be produced. Provision a \
                 YOLOv8 ONNX model at this path, or set detection.enabled = false to silence this."
            );
            Ok(Arc::new(StubObjectDetector::new(vec![])))
        }
        Err(e) => Err(e),
    }
}

/// Resolve the face detector per the [server/wiring] implementation-selection
/// matrix (Face detector row), mirroring [`select_object_detector`].
/// `face.detector_model_path` runs through [`ModelStore::ensure`]
/// ([cv/models](../../docs/cv/models.md)), verifying `face.detector_model_sha256`
/// when set:
///
/// - **file present (and, if a hash is configured, verified)** → the production
///   [`OrtRetinaFaceDetector`], its score threshold wired from
///   `face.detector_confidence`;
/// - **file absent** (`CvError::ModelNotFound`) → an inert [`StubFaceDetector`]
///   with an empty face list and a prominent startup `warn!`;
/// - **integrity failure** / any other error → propagated so startup aborts
///   (fail closed, cv/models.md D2).
async fn select_face_detector(face: &FaceConfig) -> Result<Arc<dyn FaceDetector>, CvError> {
    match ModelStore::ensure(
        &face.detector_model_path,
        face.detector_model_sha256.as_deref(),
    )
    .await
    {
        Ok(handle) => {
            ensure_ort_runtime()?;
            let detector = OrtRetinaFaceDetector::load(
                &handle,
                RetinaFaceConfig {
                    confidence_threshold: face.detector_confidence,
                    ..RetinaFaceConfig::default()
                },
            )?;
            info!(
                model = %handle.path.display(),
                sha256 = %handle.sha256,
                size = handle.size,
                "face detection: OrtRetinaFaceDetector loaded"
            );
            Ok(Arc::new(detector))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "FACE DETECTION DISABLED: face.detector_model_path does not exist, falling back to \
                 an inert StubFaceDetector — no faces will be detected or matched. Provision a \
                 RetinaFace ONNX model at this path, or set face.enabled = false to silence this."
            );
            Ok(Arc::new(StubFaceDetector { faces: vec![] }))
        }
        Err(e) => Err(e),
    }
}

/// Resolve the face embedder per the [server/wiring] matrix (Face embedder
/// row): `face.embedder_model_path` through [`ModelStore::ensure`], verifying
/// `face.embedder_model_sha256` when set:
///
/// - **file present (verified)** → the production [`OrtArcFaceEmbedder`]
///   (512-d, inputs normalized to `[-1, 1]`, cv/face.md D1);
/// - **file absent** → `StubFaceEmbedder::zeros(512)` + startup `warn!` (zero
///   embeddings never match — cv/face.md D5 — so faces are detected but never
///   matched);
/// - **integrity failure** / any other error → propagated so startup aborts.
async fn select_face_embedder(face: &FaceConfig) -> Result<Arc<dyn FaceEmbedder>, CvError> {
    match ModelStore::ensure(
        &face.embedder_model_path,
        face.embedder_model_sha256.as_deref(),
    )
    .await
    {
        Ok(handle) => {
            ensure_ort_runtime()?;
            let embedder = OrtArcFaceEmbedder::load(&handle, ArcFaceConfig::default())?;
            info!(
                model = %handle.path.display(),
                sha256 = %handle.sha256,
                size = handle.size,
                "face embedding: OrtArcFaceEmbedder loaded"
            );
            Ok(Arc::new(embedder))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "FACE EMBEDDING DISABLED: face.embedder_model_path does not exist, falling back to \
                 a zero StubFaceEmbedder — faces will be detected but never match an identity. \
                 Provision an ArcFace ONNX model at this path, or set face.enabled = false."
            );
            Ok(Arc::new(StubFaceEmbedder::zeros(512)))
        }
        Err(e) => Err(e),
    }
}

/// Resolve the audio classifier per the [server/wiring] matrix (Audio
/// classifier row), mirroring [`select_object_detector`] exactly:
/// `audio.model_path` through [`ModelStore::ensure`], verifying
/// `audio.model_sha256` when set:
///
/// - **file present (verified)** → the production [`OrtYamnetClassifier`]
///   (16 kHz mono waveform in, 521 AudioSet scores mapped to the four
///   pinned classes, cv/audio.md);
/// - **file absent** → [`StubAudioClassifier`] + a prominent startup `warn!`
///   that audio classification is inert (cv/audio.md D4);
/// - **integrity failure** / any other error → propagated so startup aborts
///   (fail closed, cv/models.md D2).
///
/// Callers gate on `audio.enabled` — with the subsystem off (the default)
/// this function is never reached and no classifier exists at all.
async fn select_audio_classifier(audio: &AudioConfig) -> Result<Arc<dyn AudioClassifier>, CvError> {
    match ModelStore::ensure(&audio.model_path, audio.model_sha256.as_deref()).await {
        Ok(handle) => {
            ensure_ort_runtime()?;
            let classifier = OrtYamnetClassifier::load(
                &handle,
                YamnetConfig {
                    confidence_threshold: audio.confidence_threshold,
                    ..YamnetConfig::default()
                },
            )?;
            info!(
                model = %handle.path.display(),
                sha256 = %handle.sha256,
                size = handle.size,
                "audio classification: OrtYamnetClassifier loaded"
            );
            Ok(Arc::new(classifier))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "AUDIO CLASSIFICATION DISABLED: audio.model_path does not exist, falling back to \
                 an inert StubAudioClassifier — no sound events will be produced and no sound \
                 can trigger recording. Provision a YAMNet ONNX model at this path, or set \
                 audio.enabled = false to silence this."
            );
            Ok(Arc::new(StubAudioClassifier::default()))
        }
        Err(e) => Err(e),
    }
}

/// Everything the audio subsystem needs at wiring time, or `None` when
/// `audio.enabled = false` — in which case **nothing** audio-related exists:
/// no classifier, no channel, no tee sender, and (at the spawn site) no
/// analyzer task ([server/wiring] step 8; the S68 Verify line).
struct AudioRig {
    classifier: Arc<dyn AudioClassifier>,
    frames_tx: tokio::sync::mpsc::Sender<falcon_stream::AudioFrameNotice>,
    frames_rx: tokio::sync::mpsc::Receiver<falcon_stream::AudioFrameNotice>,
}

impl std::fmt::Debug for AudioRig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioRig")
            .field("classifier", &self.classifier.name())
            .finish_non_exhaustive()
    }
}

async fn build_audio_rig(audio: &AudioConfig) -> Result<Option<AudioRig>, CvError> {
    if !audio.enabled {
        return Ok(None);
    }
    let classifier = select_audio_classifier(audio).await?;
    let (frames_tx, frames_rx) = tokio::sync::mpsc::channel(AUDIO_FRAME_QUEUE_CAPACITY);
    Ok(Some(AudioRig {
        classifier,
        frames_tx,
        frames_rx,
    }))
}

/// Map one teed audio frame onto the analyzer's crate-local shape
/// (cv/audio.md `AudioStreamSpec` — mirrored so `falcon-cv` never depends
/// on `falcon-stream`). Frames from a session whose audio parameters the
/// analyzer cannot decode from (no audio params at all, Opus, or PCM with
/// no companding law) are skipped; ingest only SETUPs supported codecs, so
/// these are defensive.
fn analyzer_audio_frame(n: falcon_stream::AudioFrameNotice) -> Option<AnalyzerAudioFrame> {
    let params = n.params.audio.as_ref()?;
    let spec = match params.codec {
        falcon_stream::AudioCodec::Aac => AudioStreamSpec::Aac {
            audio_specific_config: params.audio_specific_config.clone(),
        },
        falcon_stream::AudioCodec::Pcm => AudioStreamSpec::G711 {
            law: match params.law? {
                falcon_stream::PcmLaw::Ulaw => G711Law::Ulaw,
                falcon_stream::PcmLaw::Alaw => G711Law::Alaw,
            },
        },
        // Opus is never SETUP today ([stream/ingest] "Audio demux").
        falcon_stream::AudioCodec::Opus => return None,
    };
    Some(AnalyzerAudioFrame {
        camera_id: n.camera_id,
        payload: n.payload,
        spec,
    })
}

/// Run the `serve` command end-to-end against `config`. Returns when the
/// graceful shutdown root fires.
#[instrument(skip_all)]
pub(crate) async fn run_server(
    config: FalconConfig,
    guard: ObservabilityGuard,
) -> eyre::Result<()> {
    let shutdown = GracefulShutdown::new();
    // Signal handler stops the server on Ctrl-C / SIGTERM. Supervised so that
    // an unexpected early exit (before it trips shutdown itself) still brings
    // the process down rather than leaving it deaf to signals.
    let _signal_handle = spawn_supervised_unit(
        "signal-handler",
        shutdown.clone(),
        signal::install(shutdown.clone()),
    );

    let pool = Pool::connect(&config.database)
        .await
        .map_err(WiringError::Database)?;
    if config.database.auto_migrate {
        pool.migrate().await.map_err(WiringError::Database)?;
    }
    let repos = Repositories::from_pool(pool.clone());

    // Pool gauge sampler ([core/observability] catalog,
    // `falcon_db_pool_connections{state}`).
    let pool_for_metrics = pool.clone();
    let pool_metrics_cancel = shutdown.child_token();
    let pool_metrics_handle =
        spawn_supervised_unit("db-pool-metrics", shutdown.clone(), async move {
            let mut interval = tokio::time::interval(DB_POOL_SAMPLE_INTERVAL);
            loop {
                tokio::select! {
                    () = pool_metrics_cancel.cancelled() => break,
                    _ = interval.tick() => pool_for_metrics.sample_metrics(),
                }
            }
        });

    // Storage backends.
    let storage = build_storage(&config).await?;

    // Event bus.
    let event_bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(2_048));

    // Health recorder: persists every `SystemHealth` bus event into
    // `system_events`, which is what the GraphQL `systemHealth` query reads —
    // without this task the query would only ever see rows written by hand
    // ([core/event-bus] degradation-signaling convention, [api/graphql]).
    let health_sub = event_bus.subscribe();
    let health_repo = repos.system_events.clone();
    let health_cancel = shutdown.child_token();
    let health_handle = spawn_supervised_unit("health-recorder", shutdown.clone(), async move {
        record_health_events(health_sub, health_repo, health_cancel).await;
    });

    // HLS registry and per-camera assemblers (bootstrapped from DB).
    let hls_registry = HlsRegistry::new();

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
    publish_decode_backend_health(requested_backend, &decode_selection, &event_bus);

    // CV object detector + scheduler master switch ([server/wiring] matrix,
    // Object detector row). `detection.enabled = false` skips object detection
    // wholesale: no model is resolved, no camera is teed, and the
    // `DetectionScheduler` is never spawned. When enabled, the detector is the
    // production `OrtYoloDetector` if `detection.model_path` resolves through
    // `ModelStore` (sha-verified when configured), else an inert stub with a
    // loud startup warning.
    let object_detector: Option<Arc<dyn ObjectDetector>> = if config.detection.enabled {
        Some(select_object_detector(&config.detection).await?)
    } else {
        info!("detection.enabled = false; object detection skipped");
        None
    };
    // Face detector + embedder per the matrix (Face detector / Face embedder
    // rows), gated on `face.enabled`. Each resolves its model through
    // `ModelStore`: present ⇒ the production ORT impl (RetinaFace / ArcFace),
    // missing ⇒ an inert stub with a loud startup warning (the same
    // present-or-stub-with-warning rule as `select_object_detector`). This
    // wires `face.detector_model_path`/`_sha256`, `face.embedder_model_path`/
    // `_sha256`, and `face.detector_confidence` to their consumers.
    let face_detector: Option<Arc<dyn FaceDetector>> = if config.face.enabled {
        Some(select_face_detector(&config.face).await?)
    } else {
        None
    };
    let face_embedder: Option<Arc<dyn FaceEmbedder>> = if config.face.enabled {
        Some(select_face_embedder(&config.face).await?)
    } else {
        None
    };
    // Face matcher: a `CosineFaceMatcher` is built unconditionally so the
    // GraphQL `enrollFace` / `deleteFaceIdentity` mutations always have a handle
    // to `refresh()` after they commit (cv/face.md freshness contract). It is
    // only handed to the scheduler for live matching when `face.enabled`.
    let face_matcher: Arc<dyn FaceMatcher> = Arc::new(CosineFaceMatcher::new(
        Arc::new(repos.clone()),
        config.face.match_threshold,
    ));
    if let Err(e) = face_matcher.refresh().await {
        warn!(error = %e, "face matcher initial refresh failed");
    }
    let scheduler_face_matcher: Option<Arc<dyn FaceMatcher>> = if config.face.enabled {
        Some(face_matcher.clone())
    } else {
        None
    };
    let clock = WallClock::shared();

    // Audio classifier + frame channel ([server/wiring] step 8, matrix row
    // "Audio classifier"): selected ONLY when `audio.enabled = true`. With
    // the default `false`, `build_audio_rig` returns `None` and nothing
    // audio-shaped exists anywhere — no classifier, no channel, no tee on
    // any camera (ingest audio stays off too), and no analyzer task below.
    let audio_rig = build_audio_rig(&config.audio).await?;

    // CV keyframe feed: one bounded channel from the per-camera forwarders
    // into the scheduler, created up front so cameras added at runtime can
    // join it ([server/wiring] runtime lifecycle). `None` when nothing
    // consumes decoded keyframes — no scheduler ever runs. Motion gating is
    // a consumer ([stream/keyframes] "Two consumers"): a `motion_gating =
    // true` camera needs its keyframes decoded even with detection and face
    // recognition both off, so the scheduler still runs (with the inert stub
    // detector) as the decode pump feeding the gates.
    let detection_active = object_detector.is_some();
    let motion_gating_active = config.cameras.values().any(|c| c.motion_gating);
    let cv_active = detection_active || config.face.enabled || motion_gating_active;
    let (cv_tx, cv_rx) = if cv_active {
        let (tx, rx) = tokio::sync::mpsc::channel::<SchedulerKeyframe>(CV_KEYFRAME_QUEUE_CAPACITY);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // Live camera set for MQTT HA discovery ([server/mqtt] A3): the registry
    // publishes every runtime change; only created when `[mqtt]` is present.
    let (camera_set_tx, camera_set_rx) = if config.mqtt.is_some() {
        let (tx, rx) = tokio::sync::watch::channel(Vec::new());
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // Per-camera motion gates, bridged to the CV scheduler's decoded-keyframe
    // feed ([stream/recording] D8): the registry populates it per
    // `motion_gating = true` chain, the scheduler feeds it via
    // `with_motion_sink` below.
    let motion_gates = Arc::new(MotionGateDirectory::default());

    // ONE `HealthSignal` construction point for the CV components
    // (core/event-bus.md `HealthSignal`): the detection scheduler and the
    // audio analyzer share this registry, so overlapping writers of a
    // `cv:camera:{id}` component degrade the same instance under distinct
    // causes, and the `cv:persistence` component is one shared signal
    // across both deferred-write queues.
    let cv_health = falcon_core::HealthRegistry::new(event_bus.clone());
    // One recording-cursor map for the process: recorders publish their
    // position into it (via the camera registry), the CV scheduler and audio
    // analyzer read from it to stamp events with the footage they came from
    // ([core/recording-cursor], [cv/pipeline] "Event linkage").
    let recording_cursors = falcon_core::RecordingCursors::new();
    let cv_persistence_health = cv_health.component("cv:persistence");

    // Per-camera CV cleanup hooks: the camera registry invokes these on
    // every chain stop/rebuild so the scheduler and analyzer drop their
    // per-camera state ([cv/pipeline] camera removal). Hooks are registered
    // below, after the scheduler / analyzer exist.
    let cv_cleanup = Arc::new(CameraCleanupHooks::default());

    // The runtime camera registry ([server/wiring] runtime lifecycle): boot
    // populates it below; afterwards it is the single mutation point, driven
    // by the GraphQL camera mutations through `RegistryCameraLifecycle`.
    let camera_registry =
        crate::camera_registry::CameraRegistry::new(crate::camera_registry::CameraRegistryDeps {
            repos: repos.clone(),
            storage: storage.clone(),
            event_bus: event_bus.clone(),
            hls_registry: hls_registry.clone(),
            clock: clock.clone(),
            ingest: config.ingest.clone(),
            shutdown: shutdown.clone(),
            cv_keyframes: cv_tx,
            detection_active,
            face_active: config.face.enabled,
            motion_gates: motion_gates.clone(),
            // The step-7a backend's codec capability, so every gate can fail
            // open on an un-analyzable stream codec ([stream/recording] D11).
            analysis_capability: analysis_capability_from_decoder(&decode_selection.decoder),
            // Audio tee sender for every camera chain — present iff
            // `audio.enabled`; its presence also switches ingest audio on
            // ([stream/ingest] "Audio demux").
            audio_frames: audio_rig.as_ref().map(|rig| rig.frames_tx.clone()),
            camera_set: camera_set_tx,
            cv_cleanup: cv_cleanup.clone(),
            recording_cursors: recording_cursors.clone(),
        });

    for (label, cam_cfg) in &config.cameras {
        // Reconcile the configured camera into the database before anything
        // else touches it: `recordings`/`segments` rows FK-reference
        // `cameras`, and the supervisor's `set_state` must have a row to hit.
        // Config is the source of truth for identity/name/url/transport;
        // runtime state columns are left alone on update.
        let transport = match cam_cfg.transport {
            falcon_core::RtspTransport::Tcp => "tcp",
            falcon_core::RtspTransport::Udp => "udp",
        };
        match repos
            .cameras
            .get(cam_cfg.id)
            .await
            .map_err(WiringError::Database)?
        {
            None => {
                let now = clock.now();
                repos
                    .cameras
                    .create(&falcon_db::Camera {
                        id: cam_cfg.id,
                        name: cam_cfg.name.clone(),
                        url: cam_cfg.url.to_string(),
                        transport: transport.to_string(),
                        state: falcon_core::CameraState::Connecting,
                        state_detail: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .await
                    .map_err(WiringError::Database)?;
                info!(camera = %label, camera_id = %cam_cfg.id, "configured camera registered in database");
            }
            Some(mut row) => {
                row.name = cam_cfg.name.clone();
                row.url = cam_cfg.url.to_string();
                row.transport = transport.to_string();
                repos
                    .cameras
                    .update(&row)
                    .await
                    .map_err(WiringError::Database)?;
            }
        }

        // The registry builds the whole chain — HLS assembler bootstrap +
        // register, `SegmentWritten` listener, ingest per URL scheme, muxer,
        // motion gate, `Recorder`, `CameraSupervisor` on a child token, and
        // the per-camera keyframe broadcaster + CV feed when teed
        // ([server/wiring] runtime lifecycle; one code path shared with the
        // GraphQL `addCamera` / `updateCamera` mutations). Boot failures
        // abort per D3 (fail fast at boot).
        camera_registry.start(cam_cfg).await?;
        info!(camera = %label, camera_id = %cam_cfg.id, "configured camera chain started");
    }

    // Runtime-created cameras survive restarts: any `cameras` row absent from
    // the config file was created through `addCamera` in an earlier run, so
    // rebuild its chain from the row with the pinned runtime defaults
    // ([server/wiring] runtime lifecycle — config remains the source of truth
    // for config-declared cameras).
    let config_ids: std::collections::HashSet<falcon_core::CameraId> =
        config.cameras.values().map(|c| c.id).collect();
    let mut db_camera_offset = 0u32;
    loop {
        let rows = repos
            .cameras
            .list(500, db_camera_offset)
            .await
            .map_err(WiringError::Database)?;
        let page_len = rows.len();
        for row in rows {
            if config_ids.contains(&row.id) {
                continue;
            }
            let cfg = crate::camera_registry::camera_config_from_row(&row)?;
            camera_registry.start(&cfg).await?;
            info!(
                camera_id = %row.id,
                camera = %row.name,
                "runtime-created camera restored from database"
            );
        }
        if page_len < 500 {
            break;
        }
        db_camera_offset += 500;
    }

    // Disk monitor over every filesystem backend root ([storage/interface]):
    // publishes the disk gauges, feeds the readiness `disk` check against
    // `storage.disk_min_free_bytes`, and (as `DiskPressure`) drives the
    // retention sweeper's emergency eviction. Only built when a filesystem
    // backend exists — S3/memory have no local medium to watch.
    let fs_roots: Vec<std::path::PathBuf> = std::iter::once(&config.storage.primary)
        .chain(config.storage.fallbacks.iter())
        .chain(config.storage.replicas.iter())
        .filter_map(|backend| match backend {
            StorageBackendConfig::Filesystem { root } => Some(root.clone()),
            _ => None,
        })
        .collect();
    let disk_monitor = (!fs_roots.is_empty()).then(|| {
        Arc::new(DiskMonitor::new(
            fs_roots,
            config.storage.disk_min_free_bytes,
        ))
    });

    // Retention sweeper: one supervised task iterating every configured
    // camera each tick, honoring that camera's own `retention_days`
    // (0 = keep forever). Disabled outright when every camera opts out
    // ([stream/retention](../../docs/stream/retention.md) Design). When
    // `storage.disk_evict_enabled` and a disk monitor exists, the same task
    // also runs the emergency disk-pressure eviction loop (oldest-first,
    // ignoring retention_days, `storage:disk` health component).
    let retention_cameras: Vec<CameraRetention> = config
        .cameras
        .values()
        .map(|c| CameraRetention {
            camera_id: c.id,
            retention_days: c.retention_days,
        })
        .collect();
    let mut sweeper = RetentionSweeper::new(
        RetentionConfig::new(retention_cameras, std::time::Duration::from_secs(3600)),
        storage.clone(),
        repos.segments.clone(),
    );
    match (&disk_monitor, config.storage.disk_evict_enabled) {
        (Some(monitor), true) => {
            sweeper = sweeper.with_eviction(
                monitor.clone() as Arc<dyn falcon_storage::DiskPressure>,
                falcon_stream::EvictionConfig {
                    watermark_bytes: config.storage.disk_min_free_bytes,
                    hysteresis_bytes: config.storage.disk_evict_hysteresis_bytes,
                },
                falcon_core::HealthSignal::new("storage:disk", event_bus.clone()),
            );
        }
        (Some(_), false) => {
            info!(
                "disk-pressure eviction disabled (storage.disk_evict_enabled = false); \
                 below-watermark pressure degrades readiness only"
            );
        }
        (None, _) => {}
    }
    let sweep_cancel = shutdown.child_token();
    let sweep_handle = spawn_supervised("retention-sweeper", shutdown.clone(), async move {
        sweeper.run(sweep_cancel).await
    });

    // Orphan reconciliation ([stream/retention]): collects storage objects
    // under `cameras/` that no DB row references (crash-mid-put garbage).
    // One pass shortly after boot, then every `storage.orphan_sweep_interval`.
    let orphan_handle = if config.storage.orphan_sweep_enabled {
        let orphan_sweeper = falcon_stream::OrphanSweeper::new(
            falcon_stream::OrphanConfig {
                grace: config.storage.orphan_grace,
                sweep_interval: config.storage.orphan_sweep_interval,
                max_delete_per_sweep: config.storage.orphan_max_delete_per_sweep,
            },
            storage.clone(),
            repos.segments.clone(),
            repos.recordings.clone(),
        );
        let orphan_cancel = shutdown.child_token();
        Some(spawn_supervised(
            "orphan-sweeper",
            shutdown.clone(),
            async move { orphan_sweeper.run(orphan_cancel).await },
        ))
    } else {
        info!("orphan sweep disabled (storage.orphan_sweep_enabled = false)");
        None
    };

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
    let cv_handle = if let Some(mut cv_rx) = cv_rx {
        let detector = object_detector.unwrap_or_else(|| {
            Arc::new(StubObjectDetector::new(vec![])) as Arc<dyn ObjectDetector>
        });
        // Deferred-write queue: detection/face rows whose insert fails
        // during a DB outage are retried best-effort within bounds; drops
        // are loud and degrade `cv:persistence` ([cv/pipeline] deferred
        // writes, [core/event-bus] component table).
        let deferred_queue = Arc::new(falcon_cv::DeferredWriteQueue::new(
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
    };

    // Audio analyzer ([cv/audio], [server/wiring] task inventory): one
    // supervised consumer over the per-camera audio tees. Spawned iff
    // `audio.enabled` produced a rig above — with audio off there is no
    // task, no bus publisher, and no `audio_events` writer at all. Failed
    // row inserts ride the same deferred-write posture (and the same
    // `cv:persistence` component) as detection rows; the recording trigger
    // is the one-way `MotionGateDirectory::force_open` signal, wired only
    // when `audio.trigger_recording`.
    let audio_handle = audio_rig.map(|rig| {
        let AudioRig {
            classifier,
            frames_tx,
            frames_rx,
        } = rig;
        let audio_deferred = Arc::new(falcon_cv::DeferredWriteQueue::new(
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
    });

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

    // Face matcher periodic refresh: a supervised safety-net task that
    // reconciles the in-memory index with out-of-band DB edits (direct SQL,
    // restores) that bypass the enrollFace/deleteFaceIdentity mutations. The
    // interval is pinned at 60s (cv/face.md Design). Child-token `select!` so it
    // unwinds promptly on shutdown; its handle joins the drain set.
    let refresh_matcher = face_matcher.clone();
    let refresh_cancel = shutdown.child_token();
    let refresh_handle =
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
        });

    // The sampling task for the disk monitor built above.
    let disk_handle = disk_monitor.clone().map(|monitor| {
        let cancel = shutdown.child_token();
        spawn_supervised_unit("disk-monitor", shutdown.clone(), async move {
            let mut interval = tokio::time::interval(DISK_SAMPLE_INTERVAL);
            // Skip the immediate first tick: construction already sampled.
            interval.tick().await;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        // statvfs is a blocking syscall, and a dying disk is
                        // exactly when it may stall — keep it off the async
                        // workers.
                        let monitor = monitor.clone();
                        let _ = tokio::task::spawn_blocking(move || monitor.sample()).await;
                    }
                }
            }
        })
    });

    // GraphQL + HLS + health + metrics router.
    let public_origin = resolve_public_origin(&config.server)?;
    // Readiness probe over the live dependency handles (pool via the
    // repositories, object storage, disk watermark). Built before `repos` is
    // moved into the GraphQL context ([api/http] readiness Design).
    let readiness = readiness_probe(repos.clone(), storage.clone(), disk_monitor);
    let gctx = falcon_api::GraphQLContext {
        repositories: repos,
        event_bus: event_bus.clone(),
        hls_registry: hls_registry.clone(),
        public_origin,
        matcher: face_matcher,
        // The camera mutations drive the runtime registry after their DB
        // writes commit ([server/wiring] runtime lifecycle).
        camera_lifecycle: Arc::new(crate::camera_registry::RegistryCameraLifecycle::new(
            camera_registry.clone(),
        )),
        // PTZ over the ONVIF client, endpoint-mapped from
        // `cameras.*.onvif_url` (api/graphql.md PTZ, stream/onvif.md D7).
        ptz: Arc::new(crate::ptz::OnvifPtzBackend::from_config(&config)),
        // WS-Discovery behind the admin-gated `discoverCameras` query
        // (api/graphql.md discovery, stream/onvif.md).
        discovery: Arc::new(crate::discovery_backend::OnvifDiscoveryBackend),
        // The config file's zone lists, snapshotted for the `Camera.zones`
        // fallback when no `zones_json` override exists (api/graphql.md
        // zone surface; config is immutable per process, configuration.md
        // A1).
        config_zones: Arc::new(
            config
                .cameras
                .values()
                .map(|c| (c.id, c.zones.clone()))
                .collect(),
        ),
    };
    let schema = build_schema().data(gctx).finish();
    let verifier: Arc<dyn TokenVerifier> = if config.auth.enabled {
        Arc::new(
            OidcVerifier::from_config(&config.auth)
                .await
                .map_err(|e| eyre::eyre!("oidc verifier init: {e}"))?,
        )
    } else {
        Arc::new(NoAuthVerifier)
    };
    #[cfg(not(feature = "dev-noauth"))]
    if !config.auth.enabled {
        eyre::bail!(
            "auth.enabled = false but the `dev-noauth` feature is not compiled in. \
             Refusing to start without auth."
        );
    }
    let dev_noauth = !config.auth.enabled;
    // With a split ops bind (`observability.metrics_bind`), `/metrics` exists
    // only on the ops listener: the main `ApiState` gets no metrics handle, so
    // `api_router` never mounts the route ([api/http] route table).
    let metrics = MetricsHandle::new(guard.metrics_handle());
    let split_ops = config.observability.metrics_bind.is_some();
    let api_state = ApiState {
        schema,
        verifier,
        metrics: if split_ops {
            None
        } else {
            Some(metrics.clone())
        },
        enable_playground: config.server.enable_playground,
        dev_noauth,
        readiness: Some(readiness.clone()),
    };
    // Middleware: an exact-origin CORS allowlist from `server.cors_allow_origins`
    // (empty ⇒ no CORS headers) and request tracing on every route
    // ([server/wiring] HTTP-middleware row, [api/http] CORS policy).
    let mut router: Router = api_router(api_state).merge(hls_registry.router());
    // Ops UI mounted only when enabled — absent routes 404 (api/http.md D3).
    // The auth section feeds the shell's static PKCE configuration and the
    // issuer entries of the UI's Content-Security-Policy ([server/ops-ui]).
    if config.server.enable_ui {
        router = router.merge(crate::ui::ui_router(&config.auth));
    }
    // Client-IP resolution through the trusted-proxy allowlist
    // (`server.trusted_proxies`, [api/http]): every main-bind request gets a
    // `ClientIp` extension resolved from the connection's peer address and —
    // only for allowlisted peers — `X-Forwarded-For`. Load-time validation
    // already proved the entries parse, so a failure here is a bug.
    let trusted_proxies = Arc::new(
        config
            .server
            .trusted_proxy_networks()
            .map_err(|e| eyre::eyre!("server.trusted_proxies: {e}"))?,
    );
    let router = router
        .layer(axum::middleware::from_fn(track_http_metrics))
        .layer(cors_layer(&config.server.cors_allow_origins))
        .layer(axum::middleware::from_fn_with_state(
            trusted_proxies,
            resolve_client_ip,
        ))
        .layer(TraceLayer::new_for_http());

    // MQTT publisher ([server/mqtt]): optional, enabled by the `[mqtt]`
    // section. Broker credentials resolve env-indirectly like every other
    // secret; broker flaps are handled inside the task (reconnect + backoff),
    // so only cancellation ends it.
    let mqtt_handle = match (config.mqtt.clone(), camera_set_rx) {
        (Some(mqtt_cfg), Some(cameras_rx)) => {
            let password = mqtt_cfg
                .password_env
                .as_deref()
                .and_then(|var| std::env::var(var).ok());
            let bus = event_bus.clone();
            let cancel = shutdown.child_token();
            Some(spawn_supervised_unit(
                "mqtt-publisher",
                shutdown.clone(),
                crate::mqtt::run_publisher(
                    mqtt_cfg,
                    password,
                    config.audio.enabled,
                    cameras_rx,
                    bus,
                    cancel,
                ),
            ))
        }
        _ => None,
    };

    // Ops listener: `/metrics` + `/health/*` on their own bind, supervised like
    // every other long-running task so its death trips process-wide shutdown.
    let ops_handle = if let Some(ops_bind) = config.observability.metrics_bind.clone() {
        let ops_router = ops_router(OpsState {
            metrics: Some(metrics),
            readiness: Some(readiness),
        })
        .layer(TraceLayer::new_for_http());
        let ops_listener = tokio::net::TcpListener::bind(&ops_bind)
            .await
            .with_context(|| format!("bind {ops_bind} (observability.metrics_bind)"))?;
        info!(bind = %ops_bind, "starting ops server (/metrics, /health)");
        let ops_shutdown = shutdown.clone();
        Some(spawn_supervised_unit(
            "ops-http",
            shutdown.clone(),
            async move {
                if let Err(e) = axum::serve(ops_listener, ops_router)
                    .with_graceful_shutdown(async move { ops_shutdown.wait().await })
                    .await
                {
                    warn!(error = %e, "ops server exited with error");
                }
            },
        ))
    } else {
        None
    };

    info!(bind = %config.server.bind, "starting axum server");
    let listener = tokio::net::TcpListener::bind(&config.server.bind)
        .await
        .with_context(|| format!("bind {}", config.server.bind))?;
    // `ConnectInfo<SocketAddr>` feeds the client-IP resolution above; without
    // it no `ClientIp` extension is inserted and every downstream consumer
    // (auth-failure log, audit entries) omits the field.
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown({
        let shutdown = shutdown.clone();
        async move {
            shutdown.wait().await;
        }
    })
    .await?;

    // Drain the supervised long-running tasks with a bounded deadline
    // ([core/shutdown] `await_with_timeout`): after the root token has fired,
    // wait up to 30s for the camera chains (drained out of the runtime
    // registry — their child tokens are already cancelled), retention
    // sweeper, CV scheduler, and face-matcher refresh to unwind. Stragglers are
    // reported, not
    // aborted — the container runtime's SIGKILL is the hard deadline.
    let mut handles = camera_registry.drain_handles().await;
    handles.push(sweep_handle);
    if let Some(orphan_handle) = orphan_handle {
        handles.push(orphan_handle);
    }
    if let Some(cv_handle) = cv_handle {
        handles.push(cv_handle);
    }
    if let Some(audio_handle) = audio_handle {
        handles.push(audio_handle);
    }
    handles.push(refresh_handle);
    if let Some(ops_handle) = ops_handle {
        handles.push(ops_handle);
    }
    if let Some(disk_handle) = disk_handle {
        handles.push(disk_handle);
    }
    if let Some(mqtt_handle) = mqtt_handle {
        handles.push(mqtt_handle);
    }
    handles.push(pool_metrics_handle);
    handles.push(health_handle);
    let pending = await_with_timeout(handles, std::time::Duration::from_secs(30)).await;
    if pending > 0 {
        warn!(
            pending,
            "some supervised tasks did not drain before the deadline"
        );
    }

    // Checkpoint the WAL and close the pool *after* the drain
    // ([db/repositories] D9): every writer is gone by here, so the
    // `TRUNCATE` checkpoint takes the writer lock uncontended and the next
    // boot's `quick_check` reads the main database file alone. Best-effort —
    // `Pool::shutdown` logs and counts a failure rather than propagating it,
    // because every committed transaction is already durable in the WAL
    // (`synchronous=FULL`, D1) and a shutdown must not fail on tidying.
    pool.shutdown(config.database.checkpoint_on_shutdown).await;

    drop(guard);
    Ok(())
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
fn publish_decode_backend_health(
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

/// Persist every `SystemHealth` event from `sub` as a `system_events` row.
///
/// Severity mapping is pinned: `Up` → `Info`, `Degraded` → `Warn`, `Down` →
/// `Error`. Persistence is best-effort — a failed insert is logged and the
/// loop continues, because health reporting must not die over bookkeeping
/// (the live bus/MQTT/subscription paths are unaffected either way).
async fn record_health_events(
    sub: falcon_core::EventStream,
    repo: Arc<dyn SystemEventRepo>,
    cancel: tokio_util::sync::CancellationToken,
) {
    tokio::pin!(sub);
    loop {
        tokio::select! {
            () = cancel.cancelled() => break,
            evt = sub.next() => match evt {
                Some(evt) => {
                    let falcon_core::EventPayload::SystemHealth(h) = &evt.payload else {
                        continue;
                    };
                    let severity = match h.status {
                        falcon_core::HealthStatus::Up => SystemEventSeverity::Info,
                        falcon_core::HealthStatus::Degraded => SystemEventSeverity::Warn,
                        falcon_core::HealthStatus::Down => SystemEventSeverity::Error,
                    };
                    let row = SystemEventRow {
                        id: evt.id,
                        occurred_at: evt.at,
                        component: h.component.clone(),
                        severity,
                        message: h.detail.clone().unwrap_or_else(|| {
                            match h.status {
                                falcon_core::HealthStatus::Up => "up",
                                falcon_core::HealthStatus::Degraded => "degraded",
                                falcon_core::HealthStatus::Down => "down",
                            }
                            .to_string()
                        }),
                        details: None,
                    };
                    if let Err(e) = repo.record(&row).await {
                        warn!(error = %e, component = %h.component,
                            "failed to persist system health event");
                    }
                }
                None => break,
            },
        }
    }
}

type SecretResolver = Box<dyn Fn(&str) -> Option<String>>;

async fn build_storage(config: &FalconConfig) -> Result<Arc<dyn Storage>, WiringError> {
    let resolver: SecretResolver = Box::new(|name: &str| std::env::var(name).ok());
    let fsync = config.storage.fsync_on_write;
    let primary = OpendalStorage::from_config(&config.storage.primary, resolver.as_ref(), fsync)?;
    let mut fallbacks: Vec<Arc<dyn Storage>> = Vec::new();
    for cfg in &config.storage.fallbacks {
        fallbacks.push(Arc::new(OpendalStorage::from_config(
            cfg,
            resolver.as_ref(),
            fsync,
        )?));
    }
    let mut replicas: Vec<Arc<dyn Storage>> = Vec::new();
    for cfg in &config.storage.replicas {
        replicas.push(Arc::new(OpendalStorage::from_config(
            cfg,
            resolver.as_ref(),
            fsync,
        )?));
    }
    let base: Arc<dyn Storage> = if fallbacks.is_empty() && replicas.is_empty() {
        Arc::new(primary)
    } else {
        Arc::new(RedundantStorage::new(
            Arc::new(primary) as Arc<dyn Storage>,
            fallbacks,
            replicas,
            config.storage.fallback_budget,
        ))
    };
    if config.storage.encryption.enabled {
        let vault = build_key_vault(&config.storage.encryption.key_vault);
        let enc = Arc::new(ChaCha20Encryption::new(vault));
        Ok(Arc::new(EncryptedStorage::new(base, enc)) as Arc<dyn Storage>)
    } else {
        Ok(base)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// S43: a `SystemHealth` bus event lands as a `system_events` row with
    /// the pinned severity mapping, making the GraphQL `systemHealth` query
    /// observe live degradations ([core/event-bus] convention).
    #[tokio::test]
    async fn health_recorder_persists_system_health_events() {
        use falcon_core::{Event, EventPayload, HealthStatus, SystemHealthEvent};

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let repos = Repositories::from_pool(pool);
        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(record_health_events(
            bus.subscribe(),
            repos.system_events.clone(),
            cancel.clone(),
        ));

        bus.publish(Event::new(EventPayload::SystemHealth(SystemHealthEvent {
            component: "cv:persistence".into(),
            status: HealthStatus::Degraded,
            detail: Some("deferred queue overflow".into()),
        })));
        // Non-health events must be ignored, not error the loop.
        bus.publish(Event::new(EventPayload::Lagged { lost: 3 }));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let rows = loop {
            let rows = repos
                .system_events
                .list(None, Some("cv:persistence".into()), 10, 0)
                .await
                .unwrap();
            if !rows.is_empty() || std::time::Instant::now() > deadline {
                break rows;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        cancel.cancel();
        task.await.unwrap();

        assert_eq!(rows.len(), 1, "expected exactly one persisted health row");
        let row = rows.first().unwrap();
        assert_eq!(row.severity, SystemEventSeverity::Warn);
        assert_eq!(row.message, "deferred queue overflow");
    }

    /// Mirrors the wiring pattern: a long-running task that exits early (a
    /// dead retention sweeper / CV scheduler) must trip the shared root token
    /// so the whole process winds down rather than running half-alive
    /// ([architecture] D5, [core/shutdown] D1).
    #[tokio::test]
    async fn dead_supervised_task_trips_root_token() {
        let shutdown = GracefulShutdown::new();
        let handle = spawn_supervised("sweeper-like", shutdown.clone(), async {
            Err::<(), &str>("sweeper died")
        });
        let _ = handle.await;
        assert!(
            shutdown.is_shutting_down(),
            "a supervised task exit must trip the root token"
        );
    }

    /// Mirrors the post-serve drain: supervised tasks that honor their child
    /// token unwind promptly once the root fires, so `await_with_timeout`
    /// reports zero pending well inside the 30s deadline.
    #[tokio::test]
    async fn drain_joins_cancellation_aware_tasks_within_timeout() {
        let shutdown = GracefulShutdown::new();
        let mut handles = Vec::new();
        for _ in 0..3 {
            let token = shutdown.child_token();
            handles.push(spawn_supervised_unit(
                "worker",
                shutdown.clone(),
                async move {
                    token.cancelled().await;
                },
            ));
        }
        shutdown.trigger();
        let pending = await_with_timeout(handles, std::time::Duration::from_secs(30)).await;
        assert_eq!(pending, 0, "cancellation-aware tasks must drain in time");
    }

    #[test]
    fn storage_failure_maps_to_wiring_error_without_fabricated_path() {
        let storage_err = StorageError::InvalidKey {
            key: "s3://oops".into(),
            reason: "bad key",
        };
        let wiring: WiringError = storage_err.into();
        assert!(matches!(wiring, WiringError::Storage(_)));
        let msg = wiring.to_string();
        assert!(msg.starts_with("failed to build storage backend:"), "{msg}");
        // The old code fabricated a file path like "storage.primary"; the
        // honest error must not pretend a config file was read.
        assert!(!msg.contains("storage.primary"), "{msg}");
        assert!(!msg.contains("read configuration file"), "{msg}");
    }

    fn server_config(bind: &str, public_origin: Option<&str>) -> ServerConfig {
        ServerConfig {
            bind: bind.to_string(),
            public_origin: public_origin.map(|s| Url::parse(s).expect("valid test URL")),
            ..ServerConfig::default()
        }
    }

    #[test]
    fn wildcard_bind_without_public_origin_errors_naming_the_key() {
        // Default bind is the wildcard `0.0.0.0:3000`; with no public_origin the
        // http://{bind} fallback is unusable, so startup must refuse with a
        // message naming `server.public_origin`.
        let cfg = server_config("0.0.0.0:3000", None);
        let err = resolve_public_origin(&cfg).expect_err("wildcard bind must error");
        assert!(matches!(err, WiringError::PublicOrigin(_)));
        let msg = err.to_string();
        assert!(msg.contains("server.public_origin"), "{msg}");
        assert!(msg.contains("0.0.0.0:3000"), "{msg}");
    }

    #[test]
    fn ipv6_wildcard_bind_without_public_origin_errors() {
        let cfg = server_config("[::]:3000", None);
        let err = resolve_public_origin(&cfg).expect_err("ipv6 wildcard bind must error");
        assert!(matches!(err, WiringError::PublicOrigin(_)));
        assert!(err.to_string().contains("server.public_origin"), "{err}");
    }

    #[test]
    fn loopback_bind_without_public_origin_falls_back_to_http_bind() {
        let cfg = server_config("127.0.0.1:3000", None);
        let origin = resolve_public_origin(&cfg).expect("loopback fallback must succeed");
        assert_eq!(origin.as_str(), "http://127.0.0.1:3000/");
    }

    #[test]
    fn explicit_public_origin_always_wins_even_for_wildcard_bind() {
        let cfg = server_config("0.0.0.0:3000", Some("https://falcon.example.com"));
        let origin = resolve_public_origin(&cfg).expect("explicit origin must win");
        assert_eq!(origin.as_str(), "https://falcon.example.com/");
    }

    /// S62: an `auto` fallback degrades `cv:decode` with the probe reason as
    /// the detail — the standing, never-recovering degradation pinned in
    /// [core/event-bus] and [cv/pipeline] "Observability of backend state".
    #[tokio::test]
    async fn decode_fallback_degrades_cv_decode_with_reason() {
        use falcon_core::{EventPayload, HealthStatus};

        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
        let mut sub = bus.subscribe();

        let probe_reason = "nvdec probe failed at stage `kernel-driver`: no NVIDIA kernel driver";
        let selection = DecodeBackendSelection {
            decoder: Arc::new(falcon_cv::OpenH264Decoder::new()),
            backend: "openh264",
            fallback_reason: Some(probe_reason.to_owned()),
        };
        publish_decode_backend_health(DecodeBackend::Auto, &selection, &bus);

        let evt = tokio::time::timeout(std::time::Duration::from_secs(2), sub.next())
            .await
            .expect("event within deadline")
            .expect("bus open");
        let EventPayload::SystemHealth(h) = &evt.payload else {
            panic!("expected SystemHealth, got {:?}", evt.payload);
        };
        assert_eq!(h.component, "cv:decode");
        assert_eq!(h.status, HealthStatus::Degraded);
        let detail = h.detail.as_deref().expect("degradation carries a detail");
        assert!(detail.contains(probe_reason), "{detail}");
        assert!(detail.contains("openh264"), "{detail}");
        assert!(detail.contains("until restart"), "{detail}");
    }

    /// S62: a non-fallback selection publishes `cv:decode` Up naming the
    /// backend, so the selected backend is admin-visible beyond boot logs
    /// ([server/wiring] step 7a "either outcome publishes").
    #[tokio::test]
    async fn decode_selection_without_fallback_publishes_up() {
        use falcon_core::{EventPayload, HealthStatus};

        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(16));
        let mut sub = bus.subscribe();

        let selection = DecodeBackendSelection {
            decoder: Arc::new(falcon_cv::OpenH264Decoder::new()),
            backend: "openh264",
            fallback_reason: None,
        };
        publish_decode_backend_health(DecodeBackend::Cpu, &selection, &bus);

        let evt = tokio::time::timeout(std::time::Duration::from_secs(2), sub.next())
            .await
            .expect("event within deadline")
            .expect("bus open");
        let EventPayload::SystemHealth(h) = &evt.payload else {
            panic!("expected SystemHealth, got {:?}", evt.payload);
        };
        assert_eq!(h.component, "cv:decode");
        assert_eq!(h.status, HealthStatus::Up);
        let detail = h.detail.as_deref().expect("selection detail");
        assert!(detail.contains("openh264"), "{detail}");
        assert!(detail.contains("decode.backend = cpu"), "{detail}");
    }

    /// Stand-in for the step-7a selection in gate-selection tests: the CPU
    /// backend's capability (H.264 only, cv/pipeline.md D7).
    fn cpu_capability() -> AnalysisCapability {
        AnalysisCapability {
            backend: "openh264".to_string(),
            codecs: vec![VideoCodec::H264],
        }
    }

    /// The capability handed to the gates mirrors `KeyframeDecoder::supports`
    /// exactly: the CPU backend declares H.264 only (cv/pipeline.md D7), so
    /// an H.265 camera's gate fails open instead of starving
    /// ([stream/recording] D11).
    #[test]
    fn analysis_capability_mirrors_decoder_supports() {
        let decoder: Arc<dyn falcon_cv::KeyframeDecoder> =
            Arc::new(falcon_cv::OpenH264Decoder::new());
        let cap = analysis_capability_from_decoder(&decoder);
        assert_eq!(cap.backend, "openh264");
        assert!(cap.supports(VideoCodec::H264));
        assert!(
            !cap.supports(VideoCodec::H265),
            "openh264 must not claim HEVC — that is exactly the starvation the D11 latch guards"
        );
    }

    #[test]
    fn motion_gating_on_selects_luma_delta_gate() {
        // `cameras.*.motion_gating = true` selects the production
        // `LumaDeltaGate` built from the camera's thresholds; the
        // `PayloadDeltaGate` stand-in is never reachable from config
        // ([stream/recording] Design, [server/wiring] matrix).
        let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        let cfg = falcon_core::CameraConfig {
            motion_gating: true,
            ..cfg
        };
        let selected = select_motion_gate(&cfg, &cpu_capability());
        assert_eq!(selected.gate.name(), "luma_delta");
        assert!(
            selected.luma.is_some(),
            "the concrete luma handle must exist for the decoded-keyframe feed"
        );
        assert!(selected.onvif.is_none(), "onvif_events is off by default");
    }

    /// S80: with both sensors the composite leads with vision and keeps the
    /// device-backed gate in hand for the moment analysis turns out to be
    /// impossible ([stream/recording] D11 handover).
    #[test]
    fn onvif_events_with_motion_gating_selects_the_composite() {
        let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        let cfg = falcon_core::CameraConfig {
            motion_gating: true,
            onvif_events: true,
            onvif_url: Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap()),
            ..cfg
        };
        let selected = select_motion_gate(&cfg, &cpu_capability());
        assert_eq!(selected.gate.name(), "onvif_backed_luma");
        assert!(selected.luma.is_some());
        assert!(selected.onvif.is_some());
        assert!(
            build_onvif_motion_source(&cfg, &selected).is_some(),
            "an opted-in camera with an endpoint must get a driver"
        );
    }

    /// With no visual gate to lead, the device's detector *is* the gate —
    /// the shape that gives a camera Falcon cannot decode real gating
    /// instead of unconditional recording.
    #[test]
    fn onvif_events_without_motion_gating_selects_the_onvif_gate() {
        let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        let cfg = falcon_core::CameraConfig {
            motion_gating: false,
            onvif_events: true,
            onvif_url: Some(url::Url::parse("http://cam.lan/onvif/device_service").unwrap()),
            ..cfg
        };
        let selected = select_motion_gate(&cfg, &cpu_capability());
        assert_eq!(selected.gate.name(), "onvif_motion");
        assert!(selected.luma.is_none());
        assert!(selected.onvif.is_some());
    }

    /// No opt-in, no driver — the subscription is never opened speculatively.
    #[test]
    fn no_onvif_events_means_no_driver() {
        let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        let selected = select_motion_gate(&cfg, &cpu_capability());
        assert!(build_onvif_motion_source(&cfg, &selected).is_none());
    }

    /// S65: `cameras.<label>.zones` reach the gate with each zone's
    /// sensitivity resolved — an explicit `sensitivity` wins, an absent one
    /// inherits the camera's `motion_sensitivity`
    /// ([configuration] `zones[].sensitivity`).
    #[test]
    fn motion_zones_resolve_inherited_sensitivity() {
        let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        let cfg = falcon_core::CameraConfig {
            motion_gating: true,
            motion_sensitivity: 0.05,
            zones: vec![
                falcon_core::ZoneConfig {
                    name: "explicit".to_string(),
                    polygon: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                    sensitivity: Some(0.015),
                },
                falcon_core::ZoneConfig {
                    name: "inherits".to_string(),
                    polygon: vec![[0.0, 0.0], [0.5, 0.0], [0.5, 1.0], [0.0, 1.0]],
                    sensitivity: None,
                },
            ],
            ..cfg
        };
        let zones = resolve_motion_zones(&cfg);
        assert_eq!(zones.len(), 2);
        let explicit = zones.first().expect("explicit zone");
        assert_eq!(explicit.name, "explicit");
        assert!((explicit.sensitivity - 0.015).abs() < f32::EPSILON);
        let inherits = zones.get(1).expect("inheriting zone");
        assert_eq!(inherits.name, "inherits");
        assert!(
            (inherits.sensitivity - 0.05).abs() < f32::EPSILON,
            "absent zone sensitivity inherits the camera's motion_sensitivity"
        );
        assert_eq!(inherits.polygon.len(), 4);
    }

    #[test]
    fn motion_gating_off_selects_always_record() {
        // `false` selects the neutral gate, so recording is unconditional.
        let cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        let selected = select_motion_gate(&cfg, &cpu_capability());
        assert_eq!(selected.gate.name(), "always_record");
        assert!(
            selected.luma.is_none(),
            "AlwaysRecord consumes no decoded keyframes"
        );
    }

    /// S64: the `MotionGateDirectory` sink routes a decoded keyframe to the
    /// right camera's gate and ignores cameras with no registered gate.
    #[test]
    fn motion_gate_directory_routes_by_camera() {
        use falcon_cv::DecodedKeyframeSink as _;

        let dir = MotionGateDirectory::default();
        let gated = falcon_core::CameraId::new();
        let ungated = falcon_core::CameraId::new();
        let gate = Arc::new(LumaDeltaGate::new(gated, LumaDeltaConfig::default()));
        dir.insert(gated, gate);
        let image = image::DynamicImage::new_luma8(320, 180);
        // Neither call may panic; the gated camera's gate absorbs the frame,
        // the ungated camera is a no-op.
        dir.keyframe_decoded(gated, std::time::Duration::ZERO, &image);
        dir.keyframe_decoded(ungated, std::time::Duration::ZERO, &image);
        dir.remove(gated);
        dir.keyframe_decoded(gated, std::time::Duration::from_secs(2), &image);
    }

    /// S68 Verify: `audio.enabled = false` (the default) wires NOTHING — no
    /// classifier is selected, no frame channel exists, and (at the spawn
    /// site, which is gated on this same `Option`) no analyzer task is ever
    /// spawned.
    #[tokio::test]
    async fn audio_disabled_builds_no_rig_at_all() {
        let audio = falcon_core::AudioConfig::default();
        assert!(!audio.enabled, "audio must default off (cv/audio.md D7)");
        let rig = build_audio_rig(&audio).await.expect("rig build");
        assert!(rig.is_none(), "no classifier, no channel, no task");
    }

    /// S68 Verify: with audio on and no model file, the stub classifier is
    /// selected (and the selection path logs the loud warning) instead of
    /// failing startup — recording is never hostage to a CV asset
    /// ([server/wiring] D3 exception, cv/audio.md D4).
    #[tokio::test]
    async fn audio_on_with_missing_model_selects_stub() {
        let audio = falcon_core::AudioConfig {
            enabled: true,
            model_path: std::path::PathBuf::from("/nonexistent/yamnet.onnx"),
            ..falcon_core::AudioConfig::default()
        };
        let rig = build_audio_rig(&audio)
            .await
            .expect("missing model must not abort")
            .expect("enabled audio builds a rig");
        assert_eq!(rig.classifier.name(), "stub");
        assert_eq!(rig.classifier.classes(), &falcon_cv::AudioClass::ALL);
    }

    /// cv/models.md D2: an integrity failure aborts startup — a wrong-hash
    /// model must never silently degrade to the stub.
    #[tokio::test]
    async fn audio_integrity_failure_aborts() {
        use std::io::Write as _;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(b"not a real model").unwrap();
        f.flush().unwrap();
        let audio = falcon_core::AudioConfig {
            enabled: true,
            model_path: f.path().to_path_buf(),
            model_sha256: Some("00".repeat(32)),
            ..falcon_core::AudioConfig::default()
        };
        let err = build_audio_rig(&audio).await.expect_err("must abort");
        assert!(matches!(err, CvError::IntegrityFailed { .. }));
    }

    /// S68: the analyzer's trigger path — `MotionGateDirectory` as
    /// `RecordingTrigger` — forces exactly the target camera's gate open;
    /// a camera with no registered gate (AlwaysRecord) is a no-op.
    #[tokio::test]
    async fn recording_trigger_forces_only_the_target_gate() {
        use falcon_cv::RecordingTrigger as _;
        use falcon_stream::{FrameKind, MediaFrame, MotionDecision, MotionGate as _, VideoCodec};

        let dir = MotionGateDirectory::default();
        let (gated, other) = (falcon_core::CameraId::new(), falcon_core::CameraId::new());
        let gate = Arc::new(LumaDeltaGate::new(gated, LumaDeltaConfig::default()));
        let other_gate = Arc::new(LumaDeltaGate::new(other, LumaDeltaConfig::default()));
        dir.insert(gated, gate.clone());
        dir.insert(other, other_gate.clone());

        dir.force_open(gated, std::time::Duration::from_secs(30));
        // An unregistered camera never panics the trigger path.
        dir.force_open(
            falcon_core::CameraId::new(),
            std::time::Duration::from_secs(30),
        );

        let frame = MediaFrame {
            payload: bytes::Bytes::from_static(b"f"),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: std::time::Duration::ZERO,
            dts: std::time::Duration::ZERO,
            is_keyframe: false,
            received_at: jiff::Timestamp::now(),
        };
        assert_eq!(
            gate.decide(&frame).await.unwrap(),
            MotionDecision::Record,
            "the triggered camera records a visually static frame"
        );
        assert_eq!(
            other_gate.decide(&frame).await.unwrap(),
            MotionDecision::Skip,
            "a neighbor camera's gate is untouched"
        );
    }

    /// [stream/ingest] "Audio demux": `audio.enabled` reaches
    /// `RetinaCameraIngest::with_audio` through the wiring's own dispatch
    /// (`construct_camera_ingest`) — asserted on the constructed concrete
    /// ingest for both flag values — and stays off by default.
    #[test]
    fn camera_ingest_wires_the_audio_flag() {
        let mut cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        cfg.url = Url::parse("rtsp://cam.example/stream").unwrap();
        let ingest_cfg = falcon_core::IngestConfig::default();
        // The direct constructor defaults off; the wiring's flag is what
        // flips it.
        let direct = RetinaCameraIngest::new(cfg.id, &cfg).with_ingest_config(ingest_cfg.clone());
        assert!(!direct.audio_enabled());
        for enabled in [false, true] {
            let built = construct_camera_ingest(&cfg, &ingest_cfg, enabled).unwrap();
            match built {
                BuiltCameraIngest::Retina(ingest) => {
                    assert_eq!(
                        ingest.audio_enabled(),
                        enabled,
                        "the wiring must pass audio.enabled through"
                    );
                }
                BuiltCameraIngest::Synthetic(_) => panic!("rtsp:// must build the Retina ingest"),
            }
        }
        // The synthetic ingest carries no audio path; the dispatch still
        // selects it for synthetic:// regardless of the flag.
        let synthetic_cfg = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        assert!(matches!(
            construct_camera_ingest(&synthetic_cfg, &ingest_cfg, true).unwrap(),
            BuiltCameraIngest::Synthetic(_)
        ));
    }

    /// The tee-notice → analyzer-frame mapping carries codec parameters
    /// faithfully and skips what the analyzer cannot decode.
    #[test]
    fn analyzer_frame_mapping_covers_the_supported_codecs() {
        use falcon_stream::{AudioCodec, AudioParameters, PcmLaw, StreamParameters};

        let notice = |audio: Option<AudioParameters>| falcon_stream::AudioFrameNotice {
            camera_id: falcon_core::CameraId::new(),
            payload: bytes::Bytes::from_static(b"au"),
            pts: std::time::Duration::ZERO,
            received_at: jiff::Timestamp::now(),
            params: Arc::new(StreamParameters {
                audio,
                ..StreamParameters::default()
            }),
        };
        let aac = AudioParameters {
            codec: AudioCodec::Aac,
            sample_rate: 16_000,
            channels: 1,
            audio_specific_config: bytes::Bytes::from_static(&[0x14, 0x08]),
            frame_length: Some(1024),
            law: None,
        };
        let mapped = analyzer_audio_frame(notice(Some(aac))).expect("aac maps");
        assert!(matches!(
            mapped.spec,
            AudioStreamSpec::Aac { ref audio_specific_config }
                if audio_specific_config.as_ref() == [0x14, 0x08]
        ));

        let g711 = AudioParameters {
            codec: AudioCodec::Pcm,
            sample_rate: 8_000,
            channels: 1,
            audio_specific_config: bytes::Bytes::new(),
            frame_length: None,
            law: Some(PcmLaw::Alaw),
        };
        let mapped = analyzer_audio_frame(notice(Some(g711))).expect("g711 maps");
        assert!(matches!(
            mapped.spec,
            AudioStreamSpec::G711 { law: G711Law::Alaw }
        ));

        // No audio params (defensive) and Opus (never SETUP) are skipped.
        assert!(analyzer_audio_frame(notice(None)).is_none());
        let opus = AudioParameters {
            codec: AudioCodec::Opus,
            sample_rate: 48_000,
            channels: 2,
            audio_specific_config: bytes::Bytes::new(),
            frame_length: None,
            law: None,
        };
        assert!(analyzer_audio_frame(notice(Some(opus))).is_none());
    }

    #[test]
    fn rtsp_scheme_selects_retina_ingest() {
        // `cameras.*.url` with an `rtsp://` scheme selects the production ingest
        // ([server/wiring] matrix, Camera ingest row).
        let url = Url::parse("rtsp://cam.example/stream").unwrap();
        assert_eq!(select_ingest_kind(&url).unwrap(), IngestKind::Retina);
    }

    #[test]
    fn synthetic_scheme_selects_synthetic_ingest() {
        // Only the explicit `synthetic://` scheme selects the test-pattern
        // generator ([server/wiring] matrix, Camera ingest row).
        let url = Url::parse("synthetic://cam/stream").unwrap();
        assert_eq!(select_ingest_kind(&url).unwrap(), IngestKind::Synthetic);
    }

    #[test]
    fn unknown_schemes_are_wiring_errors() {
        // No silent fallback: a scheme config validation would reject must be
        // a defensive error here too, never a synthetic ingest.
        for u in ["http://cam.example/mjpeg", "https://cam.example/mjpeg"] {
            let url = Url::parse(u).unwrap();
            assert!(
                matches!(
                    select_ingest_kind(&url),
                    Err(WiringError::UnsupportedCameraScheme(_))
                ),
                "{u}"
            );
        }
    }

    #[test]
    fn synthetic_cadence_defaults_are_one_keyframe_per_segment() {
        let cam = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        let (keyframe_every, interval) = synthetic_cadence(&cam);
        assert_eq!(keyframe_every, 30);
        // 2 s segments / 30 frames ≈ 66.7 ms per frame.
        assert_eq!(interval, std::time::Duration::from_secs_f64(2.0 / 30.0));
    }

    #[test]
    fn synthetic_cadence_reads_url_parameters() {
        let mut cam = testkit::synthetic_camera_config(falcon_core::CameraId::new());
        cam.url = Url::parse("synthetic://cam/stream?fps=10&keyframe_every=5").unwrap();
        let (keyframe_every, interval) = synthetic_cadence(&cam);
        assert_eq!(keyframe_every, 5);
        assert_eq!(interval, std::time::Duration::from_secs_f64(0.1));
    }

    #[test]
    fn database_failure_maps_to_wiring_error() {
        let db_err = DbError::NotFound {
            entity: "camera",
            id: "abc".into(),
        };
        let wiring: WiringError = db_err.into();
        assert!(matches!(wiring, WiringError::Database(_)));
        assert!(
            wiring
                .to_string()
                .starts_with("failed to initialise database:"),
            "{wiring}"
        );
    }
}
