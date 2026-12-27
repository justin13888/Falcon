//! The CPU-first analysis pipeline (adr/0011-cpu-only-analysis.pkl).
//!
//! Each camera's substream is decoded continuously by one persistent
//! decoder and sampled at `detection.analysis_fps`; a Y-plane motion
//! detector and the objects already tracked decide which regions of each
//! sampled frame to look at (adr/0059), and only those regions reach the one
//! global inference scheduler. A camera's masks blank their
//! pixels in every frame before any of that, and its tracked objects are
//! grouped into review items whose severity its zones decide (adr/0047). A
//! camera whose results stay late is sampled less often until they are
//! prompt again (adr/0062). The frames decoded for all this also become the
//! camera's snapshots, thumbnails and timeline previews (adr/0065), and how
//! much moved in them its motion-activity series (adr/0070). Tracked people
//! may have their faces looked at (adr/0074), and tracked vehicles their
//! licence plates read (adr/0080), beside all this and never in its way.

mod activity;
mod camera;
mod decode;
mod device_motion;
mod emit;
mod faces;
mod feed;
mod frame;
mod inference;
mod mask;
mod merge;
mod plates;
mod regions;
mod review;
mod shedding;
mod stills;
#[cfg(any(test, feature = "mocks"))]
mod test_stream;
mod tracker;
mod zones;

pub use camera::{CameraAnalyzer, CameraAnalyzerConfig};
pub use decode::{FrameSampler, SubstreamDecoder};
pub use device_motion::{AnalysisMotion, DeviceMotion, DeviceMotionConfig, DeviceVerdict};
pub use emit::AnalysisOutputs;
pub use faces::{FaceRules, FaceStack};
pub use feed::{AnalysisAccessUnit, AnalysisFeed};
pub use frame::{PixelRect, YuvFrame};
#[cfg(any(test, feature = "mocks"))]
pub use inference::MockBatchDetector;
pub use inference::{
    BatchDetector, InferenceError, InferenceOutcome, InferenceScheduler, InferenceSchedulerConfig,
    RegionCrop,
};
pub use mask::FrameMask;
#[cfg(any(test, feature = "mocks"))]
pub use plates::MockPlateReader;
pub use plates::{PlateRead, PlateReader, PlateRules, PlateStack};
pub use regions::{MotionRegionConfig, MotionRegionDetector, RegionTargets};
pub use review::{ReviewFootage, ReviewGrouper, SeenObject};
pub use shedding::SheddingConfig;
pub use stills::keyframe_jpeg;
#[cfg(any(test, feature = "mocks"))]
pub use test_stream::moving_square_stream;
pub use tracker::{Track, TrackEvent, Tracker, TrackerConfig};
pub use zones::ZoneEvaluator;
