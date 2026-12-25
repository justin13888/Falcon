//! Model wiring, per the selection matrix. Without its model, object
//! detection or the face stack is absent, and the audio classifier falls back
//! to an inert stub.

use std::sync::Arc;

use falcon_core::{
    AudioConfig, DetectionConfig, FaceConfig, FaceGallery, PlateConfig, RuntimeSettings,
    SearchConfig,
};
use falcon_db::Repositories;
use falcon_vision::{
    AnalyzerAudioFrame, ArcFaceConfig, AudioBatchConfig, AudioBatchScheduler, AudioClassifier,
    AudioStreamSpec, BatchAudioScorer, BatchDetector, ClipEmbedder, CosineFaceMatcher, CvError,
    FaceDetector, FaceDetectorFamily, FaceEmbedder, FaceEnroller, FaceMatcher, FaceRules, G711Law,
    MatchRules, ModelHandle, ModelStore, OrtArcFaceEmbedder, OrtClip, OrtPlateReader,
    OrtYamnetClassifier, OrtYoloDetector, PlateReader, PlateRules, PlateStack, SessionTuning,
    StubAudioClassifier, YamnetConfig, YoloConfig, ensure_ort_runtime, load_face_detector,
};
use tracing::{info, warn};

use crate::face_memory::SealedFaces;

/// Capacity of the hand-off channel between the per-camera audio tees and
/// the audio analyzer ([server/wiring] pinned constants). Sized for a few
/// seconds of coded audio frames across the camera set (~50 AAC access
/// units/s/camera); the tee's `try_send` drops on overflow, so a stalled
/// analyzer costs analysis latency, never recording throughput
/// (cv/audio.md D3).
const AUDIO_FRAME_QUEUE_CAPACITY: usize = 256;

/// The provider and thread budget `detection` configures for every detector
/// session (adr/0012).
fn session_tuning(detection: &DetectionConfig) -> SessionTuning {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    SessionTuning {
        provider: detection.execution_provider,
        openvino_device: detection.openvino_device.clone(),
        intra_threads: detection.resolved_inference_threads(cores),
    }
}

/// Resolve the object detector per the [server/wiring] implementation-selection
/// matrix (Object detector row). `detection.model_path` is run through
/// [`ModelStore::ensure`] ([cv/models](../../docs/cv/models.md)), verifying
/// `detection.model_sha256` when it is set:
///
/// - **file present (and, if a hash is configured, verified)** → the production
///   [`OrtYoloDetector`], on the configured execution provider with the
///   inference pool's thread budget (adr/0012);
/// - **file absent** (`CvError::ModelNotFound`) → `None` with a prominent
///   startup `warn!` that object detection is inert, naming the missing path;
/// - **integrity failure** (`CvError::IntegrityFailed`) or any other error →
///   propagated so startup aborts (fail closed, cv/models.md D2).
///
/// The detector keeps candidates down to the tracker's low threshold, which
/// keeps tracks alive through weak frames (ByteTrack's second association).
pub(super) async fn select_object_detector(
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
                    confidence_threshold: super::wire_analysis::tracker_config(detection)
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

/// Resolve the face detector per the [server/wiring] implementation-selection
/// matrix (Face detector row), mirroring [`select_object_detector`].
/// `face.detector_model_path` runs through [`ModelStore::ensure`]
/// ([cv/models](../../docs/cv/models.md)), verifying `face.detector_model_sha256`
/// when set:
///
/// - **file present (and, if a hash is configured, verified)** → the production
///   SCRFD or RetinaFace decoder [`load_face_detector`] picks from the
///   model's output heads, its score threshold wired from
///   `face.detector_confidence`, on the execution provider and thread
///   budget `detection` configures, as the object detector runs;
/// - **file absent** (`CvError::ModelNotFound`) → `None` and a prominent
///   startup `warn!`: faces are neither matched nor enrolled;
/// - **integrity failure** / any other error → propagated so startup aborts
///   (fail closed, cv/models.md D2).
pub(super) async fn select_face_detector(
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
pub(super) async fn select_face_detector_with(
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

/// Resolve the face embedder per the [server/wiring] matrix (Face embedder
/// row): `face.embedder_model_path` through [`ModelStore::ensure`], verifying
/// `face.embedder_model_sha256` when set:
///
/// - **file present (verified)** → the production [`OrtArcFaceEmbedder`]
///   (512-d, inputs normalized to `[-1, 1]`, cv/face.md D1);
/// - **file absent** → `None` + startup `warn!`: faces are neither matched
///   nor enrolled;
/// - **integrity failure** / any other error → propagated so startup aborts.
pub(super) async fn select_face_embedder(
    face: &FaceConfig,
) -> Result<Option<Arc<dyn FaceEmbedder>>, CvError> {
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
            Ok(Some(Arc::new(embedder)))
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

/// Plate reading per the [server/wiring] matrix (Plate reader row), or `None`
/// with `plates.enabled = false`, the default, when no model is looked for
/// (adr/0080). `vehicles_found` says whether object detection runs.
///
/// - **both files present (verified)** → [`OrtPlateReader`];
/// - **either absent** → `None` + startup `warn!`: no plate is read;
/// - **integrity failure** / any other error → propagated so startup aborts.
pub(super) async fn select_plates(
    plates: &PlateConfig,
    vehicles_found: bool,
) -> Result<Option<PlateStack>, CvError> {
    select_plates_with(plates, vehicles_found, |detector, reader| {
        ensure_ort_runtime()?;
        Ok(Arc::new(OrtPlateReader::load(detector, reader)?))
    })
    .await
}

/// [`select_plates`] over an injectable `load`, so tests reach the
/// verified-model branch without an ONNX model or runtime.
pub(super) async fn select_plates_with(
    plates: &PlateConfig,
    vehicles_found: bool,
    load: impl FnOnce(&ModelHandle, &ModelHandle) -> Result<Arc<dyn PlateReader>, CvError>,
) -> Result<Option<PlateStack>, CvError> {
    if !plates.enabled {
        return Ok(None);
    }
    if !vehicles_found {
        warn!(
            "plates.enabled is set but object detection is not running: plates are only looked \
             for on tracked vehicles (adr/0080), so none will be read"
        );
        return Ok(None);
    }
    let models = async {
        let detector = ModelStore::ensure(
            &plates.detector_model_path,
            plates.detector_model_sha256.as_deref(),
        )
        .await?;
        let reader = ModelStore::ensure(
            &plates.reader_model_path,
            plates.reader_model_sha256.as_deref(),
        )
        .await?;
        Ok((detector, reader))
    };
    match models.await {
        Ok((detector, reader)) => {
            let loaded = load(&detector, &reader)?;
            info!(
                detector = %detector.path.display(),
                detector_sha256 = %detector.sha256,
                reader = %reader.path.display(),
                reader_sha256 = %reader.sha256,
                "licence plates: {} loaded",
                loaded.name()
            );
            Ok(Some(PlateStack::new(
                loaded,
                PlateRules {
                    min_confidence: plates.min_confidence,
                    match_frames: plates.match_frames,
                },
            )))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "LICENCE PLATES DISABLED: a model plates.enabled needs does not exist, so no \
                 plate will be read. Fetch the pinned models with `falcon models fetch --model \
                 plate-detector --model plate-reader`, or set plates.enabled = false."
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The embedder events are searched in words with (adr/0081), per the
/// [server/wiring] matrix (Event search row), or `None` with
/// `search.enabled = false`, the default, when no model is looked for.
///
/// - **all three files present (verified)** → [`OrtClip`];
/// - **one absent** → `None` + startup `warn!`: nothing is embedded, and a
///   search answers 503;
/// - **integrity failure** / any other error → propagated so startup aborts.
pub(super) async fn select_search(
    search: &SearchConfig,
) -> Result<Option<Arc<dyn ClipEmbedder>>, CvError> {
    select_search_with(search, |image, text, vocabulary| {
        ensure_ort_runtime()?;
        Ok(Arc::new(OrtClip::load(image, text, vocabulary)?))
    })
    .await
}

/// [`select_search`] over an injectable `load`, so tests reach the
/// verified-model branch without an ONNX model or runtime.
pub(super) async fn select_search_with(
    search: &SearchConfig,
    load: impl FnOnce(
        &ModelHandle,
        &ModelHandle,
        &ModelHandle,
    ) -> Result<Arc<dyn ClipEmbedder>, CvError>,
) -> Result<Option<Arc<dyn ClipEmbedder>>, CvError> {
    if !search.enabled {
        return Ok(None);
    }
    let models = async {
        let image = ModelStore::ensure(
            &search.image_model_path,
            search.image_model_sha256.as_deref(),
        )
        .await?;
        let text = ModelStore::ensure(&search.text_model_path, search.text_model_sha256.as_deref())
            .await?;
        let vocabulary =
            ModelStore::ensure(&search.vocabulary_path, search.vocabulary_sha256.as_deref())
                .await?;
        Ok((image, text, vocabulary))
    };
    match models.await {
        Ok((image, text, vocabulary)) => {
            let loaded = load(&image, &text, &vocabulary)?;
            info!(
                image = %image.path.display(),
                image_sha256 = %image.sha256,
                text = %text.path.display(),
                text_sha256 = %text.sha256,
                "event search: CLIP loaded"
            );
            Ok(Some(loaded))
        }
        Err(CvError::ModelNotFound { path }) => {
            warn!(
                model = %path.display(),
                "EVENT SEARCH DISABLED: a model search.enabled needs does not exist, so events \
                 cannot be searched in words. Fetch the pinned models with `falcon models fetch \
                 --model clip-image --model clip-text --model clip-vocabulary`, or set \
                 search.enabled = false."
            );
            Ok(None)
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
///   behind an [`AudioBatchScheduler`] batching windows across cameras
///   (16 kHz mono waveform in, 521 AudioSet scores mapped to the four
///   pinned classes, cv/audio.md);
/// - **file absent** → [`StubAudioClassifier`] + a prominent startup `warn!`
///   that audio classification is inert (cv/audio.md D4);
/// - **integrity failure** / any other error → propagated so startup aborts
///   (fail closed, cv/models.md D2).
///
/// Callers gate on `audio.enabled` — with the subsystem off (the default)
/// this function is never reached and no classifier exists at all.
pub(super) async fn select_audio_classifier(
    audio: &AudioConfig,
) -> Result<Arc<dyn AudioClassifier>, CvError> {
    select_audio_classifier_with(audio, load_yamnet).await
}

/// The production YAMNet loader [`select_audio_classifier`] hands
/// [`select_audio_classifier_with`].
fn load_yamnet(
    handle: &ModelHandle,
    config: YamnetConfig,
) -> Result<Arc<dyn BatchAudioScorer>, CvError> {
    ensure_ort_runtime()?;
    Ok(Arc::new(OrtYamnetClassifier::load(handle, config)?))
}

/// [`select_audio_classifier`] over an injectable scorer `load`, so tests
/// reach the verified-model branch without an ONNX model or runtime.
pub(super) async fn select_audio_classifier_with(
    audio: &AudioConfig,
    load: impl FnOnce(&ModelHandle, YamnetConfig) -> Result<Arc<dyn BatchAudioScorer>, CvError>,
) -> Result<Arc<dyn AudioClassifier>, CvError> {
    match ModelStore::ensure(&audio.model_path, audio.model_sha256.as_deref()).await {
        Ok(handle) => {
            let classifier = load(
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
                max_batch = audio.max_batch,
                scorer = classifier.name(),
                "audio classification: YAMNet scorer loaded"
            );
            // Every camera's windows share batched runs (adr/0020).
            let scheduler = AudioBatchScheduler::start(
                classifier,
                AudioBatchConfig {
                    max_batch: audio.max_batch as usize,
                    ..AudioBatchConfig::default()
                },
            )?;
            Ok(Arc::new(scheduler))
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
pub(super) struct AudioRig {
    pub(super) classifier: Arc<dyn AudioClassifier>,
    pub(super) frames_tx: tokio::sync::mpsc::Sender<falcon_ingest::AudioFrameNotice>,
    pub(super) frames_rx: tokio::sync::mpsc::Receiver<falcon_ingest::AudioFrameNotice>,
}

impl std::fmt::Debug for AudioRig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioRig")
            .field("classifier", &self.classifier.name())
            .finish_non_exhaustive()
    }
}

pub(super) async fn build_audio_rig(audio: &AudioConfig) -> Result<Option<AudioRig>, CvError> {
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
/// (cv/audio.md `AudioStreamSpec`, the analyzer's own decode contract).
/// Frames from a session whose audio parameters the
/// analyzer cannot decode from (no audio params at all, Opus, or PCM with
/// no companding law) are skipped; ingest only SETUPs supported codecs, so
/// these are defensive.
pub(super) fn analyzer_audio_frame(
    n: falcon_ingest::AudioFrameNotice,
) -> Option<AnalyzerAudioFrame> {
    let params = n.params.audio.as_ref()?;
    let spec = match params.codec {
        falcon_media::AudioCodec::Aac => AudioStreamSpec::Aac {
            audio_specific_config: params.audio_specific_config.clone(),
        },
        falcon_media::AudioCodec::Pcm => AudioStreamSpec::G711 {
            law: match params.law? {
                falcon_media::PcmLaw::Ulaw => G711Law::Ulaw,
                falcon_media::PcmLaw::Alaw => G711Law::Alaw,
            },
        },
        // Opus is never SETUP today ([stream/ingest] "Audio demux").
        falcon_media::AudioCodec::Opus => return None,
    };
    Some(AnalyzerAudioFrame {
        camera_id: n.camera_id,
        payload: n.payload,
        spec,
    })
}

/// The analysis models `run_server` hands the scheduler and the API.
pub(super) struct Models {
    /// `None` when detection is off or its model is missing: no camera is
    /// analysed.
    pub(super) object_detector: Option<Arc<dyn BatchDetector>>,
    /// Present when `face.enabled` and both face models are installed; faces
    /// are only looked for on tracked people, so the stack is inert without
    /// the object detector.
    pub(super) faces: Option<falcon_vision::FaceStack>,
    pub(super) face_matcher: Arc<dyn FaceMatcher>,
    /// Embeds enrolled photos with the models of `faces` (adr/0073); present
    /// whenever `faces` is, object detector or not.
    pub(super) face_enroller: Option<Arc<FaceEnroller>>,
}

impl Models {
    /// Put the resolved models together under `face`'s rules: a matcher over
    /// `gallery`, and with both face models present a face stack for live
    /// matching, keeping faces in `memory` while that is on, and an enroller
    /// over the same two.
    pub(super) fn assemble(
        object_detector: Option<Arc<dyn BatchDetector>>,
        face_detector: Option<Arc<dyn FaceDetector>>,
        face_embedder: Option<Arc<dyn FaceEmbedder>>,
        gallery: Arc<dyn FaceGallery>,
        face: &FaceConfig,
        memory: &Arc<SealedFaces>,
    ) -> Self {
        let face_matcher: Arc<dyn FaceMatcher> = Arc::new(CosineFaceMatcher::new(
            gallery,
            MatchRules {
                threshold: face.match_threshold,
                margin: face.match_margin,
                unknown_below: face.unknown_threshold,
            },
        ));
        let faces = match (face_detector, face_embedder) {
            (Some(detector), Some(embedder)) => Some(falcon_vision::FaceStack {
                detector,
                embedder,
                matcher: face_matcher.clone(),
                rules: FaceRules {
                    min_size: face.min_face_size as f32,
                    min_sharpness: face.min_sharpness,
                    min_confidence: face.recognition_confidence,
                    match_frames: face.match_frames,
                },
                memory: memory.for_analysis(),
            }),
            _ => None,
        };
        let face_enroller = faces.as_ref().map(|stack| {
            Arc::new(FaceEnroller::new(
                stack.detector.clone(),
                stack.embedder.clone(),
            ))
        });
        Self {
            object_detector,
            faces,
            face_matcher,
            face_enroller,
        }
    }
}

/// Resolve every analysis model per the selection matrix. Faces nobody is
/// recognised by are kept in `memory` while it is on.
pub(super) async fn select(
    config: &RuntimeSettings,
    repos: &Repositories,
    memory: &Arc<SealedFaces>,
) -> eyre::Result<Models> {
    // Object detection master switch (adr/0011): `detection.enabled =
    // false`, or a missing model, leaves no camera analysed at all.
    let object_detector: Option<Arc<dyn BatchDetector>> = if config.detection.enabled {
        select_object_detector(&config.detection).await?
    } else {
        info!("detection.enabled = false; object detection skipped");
        None
    };
    if config.face.enabled && object_detector.is_none() {
        warn!(
            "face.enabled is set but object detection is not running: faces are only looked for \
             on tracked people (adr/0011), so no face matches will be produced"
        );
    }
    // Face detector + embedder per the matrix (Face detector / Face embedder
    // rows), gated on `face.enabled`. Each resolves its model through
    // `ModelStore`: present ⇒ the production ORT impl (RetinaFace / ArcFace),
    // missing ⇒ `None` with a loud startup warning, as in
    // `select_object_detector`. This
    // wires `face.detector_model_path`/`_sha256`, `face.embedder_model_path`/
    // `_sha256`, and `face.detector_confidence` to their consumers.
    let face_detector: Option<Arc<dyn FaceDetector>> = if config.face.enabled {
        select_face_detector(&config.face, &config.detection).await?
    } else {
        None
    };
    let face_embedder: Option<Arc<dyn FaceEmbedder>> = if config.face.enabled {
        select_face_embedder(&config.face).await?
    } else {
        None
    };
    // Face matcher: a `CosineFaceMatcher` is built unconditionally so the
    // API's face enrollment and deletion always have a handle
    // to `refresh()` after they commit (cv/face.md freshness contract). It is
    // only handed to the scheduler for live matching when `face.enabled`.
    let models = Models::assemble(
        object_detector,
        face_detector,
        face_embedder,
        Arc::new(repos.clone()),
        &config.face,
        memory,
    );
    if let Err(e) = models.face_matcher.refresh().await {
        warn!(error = %e, "face matcher initial refresh failed");
    }
    Ok(models)
}
