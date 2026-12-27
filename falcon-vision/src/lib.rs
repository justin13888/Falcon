//! Falcon vision: the motion gates (luma delta, ONVIF events), the
//! `ObjectDetector`, `FaceDetector`, `FaceEmbedder` and `FaceMatcher` traits
//! with their ONNX Runtime implementations, audio classification, the
//! `CameraAnalyzer` that runs them over one camera's stream (adr/0011), and
//! the `DetectionScheduler` that decodes keyframes for the motion gates.
//! Findings leave through the `falcon-core` ports, never the database
//! (adr/0077).

mod analysis;
mod audio;
mod clip;
mod coco;
mod decoder;
mod deferred;
mod describe;
mod detector;
mod enroll;
mod error;
mod face;
mod face_align;
mod image_ops;
mod matcher;
mod model_store;
mod motion;
mod ort_arcface;
mod ort_clip;
mod ort_face;
mod ort_plate;
mod ort_retinaface;
mod ort_runtime;
mod ort_scrfd;
mod ort_yamnet;
mod ort_yolo;
mod pcm;
mod scheduler;

pub use analysis::{
    AnalysisAccessUnit, AnalysisFeed, AnalysisMotion, AnalysisOutputs, BatchDetector,
    CameraAnalyzer, CameraAnalyzerConfig, DeviceMotion, DeviceMotionConfig, DeviceVerdict,
    FaceRules, FaceStack, FrameMask, FrameSampler, InferenceError, InferenceOutcome,
    InferenceScheduler, InferenceSchedulerConfig, MotionRegionConfig, MotionRegionDetector,
    PixelRect, PlateRead, PlateReader, PlateRules, PlateStack, RegionCrop, RegionTargets,
    ReviewFootage, ReviewGrouper, SeenObject, SheddingConfig, SubstreamDecoder, Track, TrackEvent,
    Tracker, TrackerConfig, YuvFrame, ZoneEvaluator, keyframe_jpeg,
};
pub use audio::{
    AnalyzerAudioFrame, AudioAnalyzer, AudioAnalyzerConfig, AudioBatchConfig, AudioBatchError,
    AudioBatchScheduler, AudioClass, AudioClassifier, AudioStreamSpec, BatchAudioScorer,
    ClassScores, RecordingTrigger, SoundEvent, StubAudioClassifier,
};
pub use clip::ClipEmbedder;
pub use coco::{COCO_CLASSES, label_for_class};
pub use decoder::{KeyframeCodec, KeyframeDecoder, OpenH264Decoder, TimedDecoder};
pub use deferred::{DeferredWrite, DeferredWriteQueue};
pub use describe::{Describer, OrtSmolVlm};
pub use detector::{BoundingBox, Detection, ObjectDetector, StubObjectDetector};
pub use enroll::{EnrollError, FaceEnroller};
pub use error::CvError;
pub use face::{
    FaceDetection, FaceDetector, FaceEmbedder, FaceEmbedding, FaceMatch, FaceMatcher, FaceVerdict,
    StubFaceDetector, StubFaceEmbedder, cosine_similarity,
};
pub use face_align::align_face;
pub use matcher::{CosineFaceMatcher, MatchRules};
pub use model_store::{ModelHandle, ModelStore};
pub use motion::onvif::{
    OnvifBackedGate, OnvifMotionFanout, OnvifMotionGate, OnvifMotionSink, OnvifMotionSource,
};
pub use motion::{
    ANALYSIS_HEIGHT, ANALYSIS_WIDTH, AnalysisCapability, LumaDeltaConfig, LumaDeltaGate,
    MotionZone, STARVATION_FAIL_OPEN_KEYFRAMES,
};
pub use ort_arcface::{ArcFaceConfig, OrtArcFaceEmbedder};
pub use ort_clip::OrtClip;
pub use ort_face::{FaceDetectorFamily, load_face_detector};
pub use ort_plate::OrtPlateReader;
pub use ort_retinaface::{OrtRetinaFaceDetector, RetinaFaceConfig};
pub use ort_runtime::{OrtRuntimeProbe, ProviderChoice, SessionTuning, ensure_ort_runtime};
pub use ort_scrfd::{OrtScrfdDetector, ScrfdConfig};
pub use ort_yamnet::{
    OrtYamnetClassifier, YAMNET_CLASS_COUNT, YAMNET_CLASS_GROUPS, YamnetConfig, map_yamnet_scores,
};
pub use ort_yolo::{OrtYoloDetector, YoloConfig};
pub use pcm::{
    ANALYSIS_BUFFER_SAMPLES, ANALYSIS_HOP_SAMPLES, ANALYSIS_SAMPLE_RATE, ANALYSIS_WINDOW_SAMPLES,
    AacPcmDecoder, AnalysisAccumulator, G711Law, MonoResampler, PcmChunk, decode_g711,
    downmix_mono,
};
pub use scheduler::{DecodedKeyframeSink, DetectionScheduler, SchedulerConfig, SchedulerKeyframe};

#[cfg(any(test, feature = "mocks"))]
pub use analysis::{MockBatchDetector, MockPlateReader, moving_square_stream};
#[cfg(any(test, feature = "mocks"))]
pub use audio::MockAudioClassifier;
#[cfg(any(test, feature = "mocks"))]
pub use decoder::{ConstantDecoder, MockKeyframeDecoder};
#[cfg(any(test, feature = "mocks"))]
pub use detector::MockObjectDetector;
#[cfg(any(test, feature = "mocks"))]
pub use face::{MockFaceDetector, MockFaceEmbedder, MockFaceMatcher};
