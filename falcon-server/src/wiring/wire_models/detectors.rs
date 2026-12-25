//! The object and face models.

use std::sync::Arc;

use falcon_core::{DetectionConfig, FaceConfig};
use falcon_vision::{
    ArcFaceConfig, BatchDetector, CvError, FaceDetector, FaceDetectorFamily, FaceEmbedder,
    ModelHandle, ModelStore, OrtArcFaceEmbedder, OrtYoloDetector, SessionTuning, YoloConfig,
    ensure_ort_runtime, load_face_detector,
};
use tracing::{info, warn};

/// The provider and thread budget `detection` configures for the object, face
/// and sound models (adr/0012). The plate, search and description models keep
/// one CPU thread each, which paces them (adr/0080, adr/0081, adr/0083).
pub(super) fn session_tuning(detection: &DetectionConfig) -> SessionTuning {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    SessionTuning {
        provider: detection.execution_provider,
        openvino_device: detection.openvino_device.clone(),
        intra_threads: detection.resolved_inference_threads(cores),
    }
}

/// Resolve the object detector.
/// `detection.model_path` is run through [`ModelStore::ensure`], verifying
/// `detection.model_sha256` when it is set:
///
/// - **file present (and, if a hash is configured, verified)** → the production
///   [`OrtYoloDetector`], on the configured execution provider with the
///   inference pool's thread budget (adr/0012);
/// - **file absent** (`CvError::ModelNotFound`) → `None` with a prominent
///   startup `warn!` that object detection is inert, naming the missing path;
/// - **integrity failure** (`CvError::IntegrityFailed`) or any other error →
///   propagated so startup aborts (fail closed).
///
/// The detector keeps candidates down to the tracker's low threshold, which
/// keeps tracks alive through weak frames (ByteTrack's second association).
pub(in crate::wiring) async fn select_object_detector(
    detection: &DetectionConfig,
) -> Result<Option<Arc<dyn BatchDetector>>, CvError> {
    match ModelStore::ensure(&detection.model_path, detection.model_sha256.as_deref()).await {
        Ok(handle) => {
            // Preflight before the first ORT call: `ort` is `load-dynamic`
            // and *panics* when libonnxruntime is absent, which would leave
            // analysis panicking on every restart instead of failing here.
            ensure_ort_runtime()?;
            let tuning = session_tuning(detection);
            let detector = OrtYoloDetector::load_tuned(
                &handle,
                YoloConfig {
                    input_size: detection.input_size,
                    confidence_threshold: crate::wiring::wire_analysis::tracker_config(detection)
                        .low_confidence,
                    ..YoloConfig::default()
                },
                &tuning,
            )?;
            info!(
                model = %handle.path.display(),
                sha256 = %handle.sha256,
                size = handle.size,
                provider = detector.provider().as_str(),
                threads = tuning.intra_threads,
                "object detection: OrtYoloDetector loaded"
            );
            Ok(Some(Arc::new(detector)))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "OBJECT DETECTION DISABLED: detection.model_path does not exist — no detection \
                 or face events will be produced. Install the pinned detector with `falcon \
                 models fetch`, or set detection.enabled = false to silence this."
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Resolve the face detector, mirroring [`select_object_detector`].
/// `face.detector_model_path` runs through [`ModelStore::ensure`], verifying
/// `face.detector_model_sha256` when set:
///
/// - **file present (and, if a hash is configured, verified)** → the production
///   SCRFD or RetinaFace decoder [`load_face_detector`] picks from the
///   model's output heads, its score threshold wired from
///   `face.detector_confidence`, on the execution provider and thread
///   budget `detection` configures, as the object detector runs;
/// - **file absent** (`CvError::ModelNotFound`) → `None` and a prominent
///   startup `warn!`: faces are neither matched nor enrolled;
/// - **integrity failure** / any other error → propagated so startup aborts
///   (fail closed).
pub(in crate::wiring) async fn select_face_detector(
    face: &FaceConfig,
    detection: &DetectionConfig,
) -> Result<Option<Arc<dyn FaceDetector>>, CvError> {
    select_face_detector_with(face, detection, |handle, confidence, tuning| {
        ensure_ort_runtime()?;
        load_face_detector(handle, confidence, tuning)
    })
    .await
}

/// [`select_face_detector`] over an injectable `load`, so tests reach the
/// verified-model branch without an ONNX model or runtime.
pub(in crate::wiring) async fn select_face_detector_with(
    face: &FaceConfig,
    detection: &DetectionConfig,
    load: impl FnOnce(
        &ModelHandle,
        f32,
        &SessionTuning,
    ) -> Result<(Arc<dyn FaceDetector>, FaceDetectorFamily), CvError>,
) -> Result<Option<Arc<dyn FaceDetector>>, CvError> {
    match ModelStore::ensure(
        &face.detector_model_path,
        face.detector_model_sha256.as_deref(),
    )
    .await
    {
        Ok(handle) => {
            let tuning = session_tuning(detection);
            let (detector, family) = load(&handle, face.detector_confidence, &tuning)?;
            info!(
                model = %handle.path.display(),
                sha256 = %handle.sha256,
                size = handle.size,
                ?family,
                "face detection: {} loaded",
                detector.name()
            );
            Ok(Some(detector))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "FACE RECOGNITION DISABLED: face.detector_model_path does not exist — no faces \
                 will be detected, matched or enrolled. Fetch the pinned SCRFD model with `falcon models fetch --model scrfd-500m`, or set \
                 face.enabled = false to silence this."
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Resolve the face embedder: `face.embedder_model_path` through [`ModelStore::ensure`], verifying
/// `face.embedder_model_sha256` when set:
///
/// - **file present (verified)** → the production [`OrtArcFaceEmbedder`]
///   (512-d, inputs normalized to `[-1, 1]`), on the execution provider and
///   thread budget `detection` configures;
/// - **file absent** → `None` + startup `warn!`: faces are neither matched
///   nor enrolled;
/// - **integrity failure** / any other error → propagated so startup aborts.
pub(in crate::wiring) async fn select_face_embedder(
    face: &FaceConfig,
    detection: &DetectionConfig,
) -> Result<Option<Arc<dyn FaceEmbedder>>, CvError> {
    select_face_embedder_with(face, detection, |handle, tuning| {
        ensure_ort_runtime()?;
        Ok(Arc::new(OrtArcFaceEmbedder::load(
            handle,
            ArcFaceConfig::default(),
            tuning,
        )?))
    })
    .await
}

/// [`select_face_embedder`] over an injectable `load`, so tests reach the
/// verified-model branch without an ONNX model or runtime.
pub(in crate::wiring) async fn select_face_embedder_with(
    face: &FaceConfig,
    detection: &DetectionConfig,
    load: impl FnOnce(&ModelHandle, &SessionTuning) -> Result<Arc<dyn FaceEmbedder>, CvError>,
) -> Result<Option<Arc<dyn FaceEmbedder>>, CvError> {
    match ModelStore::ensure(
        &face.embedder_model_path,
        face.embedder_model_sha256.as_deref(),
    )
    .await
    {
        Ok(handle) => {
            let embedder = load(&handle, &session_tuning(detection))?;
            info!(
                model = %handle.path.display(),
                sha256 = %handle.sha256,
                size = handle.size,
                "face embedding: {} loaded",
                embedder.name()
            );
            Ok(Some(embedder))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "FACE RECOGNITION DISABLED: face.embedder_model_path does not exist — no faces \
                 will be matched or enrolled. Fetch the pinned ArcFace model with `falcon models fetch --model arcface-mbf`, \
                 or set face.enabled = false."
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}
