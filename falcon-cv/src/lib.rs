//! Falcon computer vision: `ObjectDetector`, `FaceDetector`, `FaceEmbedder`,
//! `FaceMatcher` traits and ONNX Runtime backed implementations, plus a
//! `DetectionScheduler` that runs the CV pipeline against a keyframe stream.

pub mod coco;
pub mod decoder;
pub mod deferred;
pub mod detector;
pub mod error;
pub mod face;
pub mod image_ops;
pub mod matcher;
pub mod model_store;
pub mod ort_arcface;
pub mod ort_retinaface;
pub mod ort_yolo;
pub mod scheduler;

pub use coco::{COCO_CLASSES, LabelCategory, categorize, label_for_class};
pub use decoder::backend::{
    DECODE_BACKEND_LABELS, DecodeBackendError, DecodeBackendSelection, record_backend_active,
    select_decode_backend,
};
pub use decoder::nvdec::{
    NvdecDecoder, NvdecEngine, NvdecProbe, NvdecProbeError, NvdecProbeStage, RuntimeNvdecProbe,
};
pub use decoder::{KeyframeDecoder, OpenH264Decoder, TimedDecoder};
pub use deferred::{DeferredWrite, DeferredWriteQueue};
pub use detector::{BoundingBox, Detection, ObjectDetector, StubObjectDetector};
pub use error::CvError;
pub use face::{
    FaceDetection, FaceDetector, FaceEmbedder, FaceEmbedding, FaceMatch, FaceMatcher,
    StubFaceDetector, StubFaceEmbedder, cosine_similarity,
};
pub use matcher::CosineFaceMatcher;
pub use model_store::{ModelHandle, ModelStore};
pub use ort_arcface::{ArcFaceConfig, OrtArcFaceEmbedder};
pub use ort_retinaface::{OrtRetinaFaceDetector, RetinaFaceConfig};
pub use ort_yolo::{OrtYoloDetector, YoloConfig};
pub use scheduler::{DecodedKeyframeSink, DetectionScheduler, SchedulerConfig, SchedulerKeyframe};

#[cfg(any(test, feature = "mocks"))]
pub use decoder::{ConstantDecoder, MockKeyframeDecoder};
#[cfg(any(test, feature = "mocks"))]
pub use detector::MockObjectDetector;
#[cfg(any(test, feature = "mocks"))]
pub use face::{MockFaceDetector, MockFaceEmbedder, MockFaceMatcher};
