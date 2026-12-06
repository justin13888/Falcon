//! The CPU-first analysis pipeline (adr/0011-cpu-only-analysis.pkl).
//!
//! Each camera's substream is decoded continuously by one persistent
//! decoder and sampled at `detection.analysis_fps`; a Y-plane motion
//! detector turns each sampled frame into regions, and only those regions
//! reach the one global inference scheduler.

mod camera;
mod decode;
mod device_motion;
mod emit;
mod faces;
mod feed;
mod frame;
mod inference;
mod merge;
mod regions;
#[cfg(test)]
mod test_stream;
mod tracker;

pub use camera::{CameraAnalyzer, CameraAnalyzerConfig};
pub use decode::{FrameSampler, SubstreamDecoder};
pub use device_motion::{AnalysisMotion, DeviceMotion, DeviceMotionConfig, DeviceVerdict};
pub use emit::AnalysisOutputs;
pub use faces::FaceStack;
pub use feed::{AnalysisAccessUnit, AnalysisFeed};
pub use frame::{PixelRect, YuvFrame};
#[cfg(any(test, feature = "mocks"))]
pub use inference::MockBatchDetector;
pub use inference::{
    BatchDetector, InferenceError, InferenceOutcome, InferenceScheduler, InferenceSchedulerConfig,
    RegionCrop,
};
pub use regions::{MotionRegionConfig, MotionRegionDetector};
pub use tracker::{Track, TrackEvent, Tracker, TrackerConfig};
