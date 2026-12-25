//! Ingest limits and object detection.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use validator::{Validate, ValidationError};

use super::humantime_serde_compat;

/// Global RTSP ingest tuning ([stream/ingest](../../docs/stream/ingest.md)).
///
/// These bound how long a camera session may sit in an undetectable-failure
/// state: without them, a half-open TCP connection or a camera that stops
/// sending frames would hang the session until the OS gave up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct IngestConfig {
    /// Budget for *each* RTSP setup phase (DESCRIBE, SETUP, PLAY). On
    /// expiry the attempt fails with `StreamError::Timeout` and the camera
    /// supervisor retries with backoff.
    #[serde(with = "humantime_serde_compat")]
    pub connect_timeout: Duration,
    /// Maximum silence between demuxed frames before the session is
    /// declared dead and torn down for supervisor-driven reconnect.
    #[serde(with = "humantime_serde_compat")]
    pub read_timeout: Duration,
    /// Consecutive malformed access units tolerated (each skipped and
    /// counted) before the session is torn down
    /// ([stream/ingest](../../docs/stream/ingest.md) invalid-frame gate).
    pub max_consecutive_invalid_frames: u32,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(30),
            max_consecutive_invalid_frames: 30,
        }
    }
}

/// Which ONNX Runtime execution provider runs the detector
/// (adr/0012-inference-runtime-models.pkl).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionProvider {
    /// OpenVINO when the loaded runtime offers it, otherwise the CPU
    /// provider.
    #[default]
    Auto,
    /// OpenVINO only: startup fails when the runtime lacks it.
    Openvino,
    /// The default CPU provider only.
    Cpu,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct DetectionConfig {
    /// Master switch.
    pub enabled: bool,
    /// Frames per second each camera's analysis stream is sampled at
    /// (adr/0011-cpu-only-analysis.pkl). Every access unit is still decoded,
    /// because a P-frame needs its predecessors; only this many frames a
    /// second reach motion analysis and inference.
    #[validate(range(min = 0.5, max = 30.0))]
    pub analysis_fps: f32,
    /// Analysis lag, from a frame's arrival to its detections, past which a
    /// result is late. A camera whose results stay late is sampled less
    /// often until they come within half of this again (adr/0062).
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_analysis_lag_threshold"))]
    pub analysis_lag_threshold: Duration,
    /// Rate, in frames per second, late results never lower a camera's
    /// sampling below (adr/0062). At or above `analysis_fps`, the rate is
    /// never lowered.
    #[validate(range(min = 0.5, max = 30.0))]
    pub analysis_fps_floor: f32,
    /// Path to the detector ONNX model: a YOLO11n or YOLOv8n export. The
    /// default is the pinned `yolo11n` that `falcon models fetch` installs
    /// and the image bundles (adr/0055).
    pub model_path: PathBuf,
    /// Optional SHA-256 of the ONNX model (lowercase hex). Verified at startup.
    pub model_sha256: Option<String>,
    /// Square input side the detector model was exported at, in pixels.
    /// A multiple of 32, as YOLO's strides require.
    #[validate(range(min = 160, max = 1280), custom(function = "validate_input_size"))]
    pub input_size: u32,
    /// Execution provider selection (adr/0012).
    pub execution_provider: ExecutionProvider,
    /// OpenVINO `device_type` when OpenVINO runs: `CPU`, `GPU` (the Intel
    /// iGPU) or `AUTO`, which lets OpenVINO choose.
    #[validate(length(min = 1))]
    pub openvino_device: String,
    /// Cores the inference pool may use. `0` means every core but one, so
    /// the async runtime keeps headroom for recording and HTTP (adr/0011).
    #[validate(range(max = 256))]
    pub inference_threads: u32,
    /// Most regions, across cameras, run as one inference batch.
    #[validate(range(min = 1, max = 32))]
    pub max_batch: u32,
    /// Most regions, around tracked objects and motion, one analysed frame
    /// submits to inference; more are merged until this many remain
    /// (adr/0059).
    #[validate(range(min = 1, max = 16))]
    pub max_regions_per_frame: u32,
    /// Rows a frame is averaged down to before motion is looked for, as
    /// near as an integer factor comes (adr/0058). More finds smaller
    /// objects and lets more noise through.
    #[validate(range(min = 50, max = 720))]
    pub motion_frame_height: u32,
    /// Ask for a larger luma change in a contrasty scene, up to twice the
    /// camera's `motion_luma_threshold`, and ignore change beyond the
    /// scene's light and dark extremes (adr/0058).
    pub motion_contrast_normalization: bool,
    /// How long the motion background is learnt, with no motion reported,
    /// when analysis starts and after every lighting change (adr/0058).
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_motion_calibration"))]
    pub motion_calibration: Duration,
    /// Share of the unmasked frame that must change at once for the change
    /// to be lighting rather than motion (adr/0058).
    #[validate(range(min = 0.1, max = 1.0))]
    pub motion_lightswitch_fraction: f32,
    /// How long change must stay in place to become background and stop
    /// triggering inference (adr/0058).
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_motion_static_time"))]
    pub motion_static_time: Duration,
    /// Consecutive analysed frames with motion before the first is
    /// inferred (adr/0058).
    #[validate(range(min = 1, max = 30))]
    pub motion_min_frames: u32,
    /// Median confidence, over its latest frames, a tracked object needs to
    /// be reported (adr/0059).
    #[validate(range(min = 0.0, max = 1.0))]
    pub confidence_threshold: f32,
    /// Debounce per (camera, label) so a still scene of the same person
    /// doesn't flood subscribers.
    #[serde(with = "humantime_serde_compat")]
    pub event_debounce: Duration,
    /// How long a camera's review item stays open with none of its objects
    /// seen before it closes (adr/0038). Objects seen within it join the
    /// same item. At least one second, the granularity at which an open
    /// item is checked for having gone quiet.
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_review_gap"))]
    pub review_gap: Duration,
    /// Consecutive keyframe-decode failures per camera before the
    /// `cv:camera:{id}` health component degrades (first success recovers).
    /// `0` disables the degradation signal (failures are still counted).
    pub decode_failure_threshold: u32,
    /// Capacity of the deferred-write queue holding detection/face rows
    /// whose DB insert failed (shared across kinds). Overflow drops the
    /// oldest entry loudly and degrades `cv:persistence`.
    pub write_retry_capacity: u32,
    /// Deferred rows older than this are dropped (loudly) instead of
    /// retried forever.
    #[serde(with = "humantime_serde_compat")]
    pub write_retry_max_age: Duration,
}

impl Default for DetectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            analysis_fps: 5.0,
            analysis_lag_threshold: Duration::from_secs(1),
            analysis_fps_floor: 1.0,
            model_path: PathBuf::from("models/yolo11n.onnx"),
            model_sha256: None,
            input_size: 320,
            execution_provider: ExecutionProvider::Auto,
            openvino_device: "AUTO".to_string(),
            inference_threads: 0,
            max_batch: 4,
            max_regions_per_frame: 3,
            motion_frame_height: 100,
            motion_contrast_normalization: true,
            motion_calibration: Duration::from_secs(1),
            motion_lightswitch_fraction: 0.6,
            motion_static_time: Duration::from_secs(10),
            motion_min_frames: 2,
            confidence_threshold: 0.45,
            event_debounce: Duration::from_secs(10),
            review_gap: Duration::from_secs(30),
            decode_failure_threshold: 10,
            write_retry_capacity: 512,
            write_retry_max_age: Duration::from_secs(300),
        }
    }
}

impl DetectionConfig {
    /// The inference pool's core count: `inference_threads`, or every core
    /// but one (at least one) when it is `0` (adr/0011).
    #[must_use]
    pub fn resolved_inference_threads(&self, available_cores: usize) -> usize {
        match self.inference_threads {
            0 => available_cores.saturating_sub(1).max(1),
            n => n as usize,
        }
    }
}

/// Lower bound on `detection.review_gap`: a gap shorter than the
/// one-second review tick would close the open item on every analysed frame,
/// one review item per frame instead of per activity (adr/0038).
fn validate_review_gap(gap: &Duration) -> Result<(), ValidationError> {
    if *gap >= Duration::from_secs(1) {
        Ok(())
    } else {
        Err(ValidationError::new("review_gap")
            .with_message("detection.review_gap must be at least 1s".into()))
    }
}

/// Bounds on `detection.analysis_lag_threshold`: under a tenth of a second
/// a healthy pool reads as late, and past ten seconds a camera is all but
/// unwatched before anything is done about it (adr/0062).
fn validate_analysis_lag_threshold(lag: &Duration) -> Result<(), ValidationError> {
    if (Duration::from_millis(100)..=Duration::from_secs(10)).contains(lag) {
        Ok(())
    } else {
        Err(ValidationError::new("analysis_lag_threshold")
            .with_message("detection.analysis_lag_threshold must be between 100ms and 10s".into()))
    }
}

/// Upper bound on `detection.motion_calibration`: a camera sees no motion
/// for this long after every lighting change (adr/0058).
fn validate_motion_calibration(time: &Duration) -> Result<(), ValidationError> {
    if *time <= Duration::from_secs(60) {
        Ok(())
    } else {
        Err(ValidationError::new("motion_calibration")
            .with_message("detection.motion_calibration must be at most 60s".into()))
    }
}

/// Bounds on `detection.motion_static_time`: below a second a person who
/// pauses becomes background, and without an end a change that stays, like
/// a moved chair, would be inferred for good (adr/0058).
fn validate_motion_static_time(time: &Duration) -> Result<(), ValidationError> {
    if (Duration::from_secs(1)..=Duration::from_secs(3600)).contains(time) {
        Ok(())
    } else {
        Err(ValidationError::new("motion_static_time")
            .with_message("detection.motion_static_time must be between 1s and 1h".into()))
    }
}

fn validate_input_size(size: u32) -> Result<(), ValidationError> {
    if size.is_multiple_of(32) {
        Ok(())
    } else {
        Err(ValidationError::new("detection_input_size")
            .with_message("detection.input_size must be a multiple of 32".into()))
    }
}

/// Biometric data of people who never enrolled is kept for days, not years.
pub(super) fn validate_memory_retention(time: &Duration) -> Result<(), ValidationError> {
    let hour = Duration::from_secs(60 * 60);
    if (hour..=24 * 90 * hour).contains(time) {
        Ok(())
    } else {
        Err(ValidationError::new("memory_retention")
            .with_message("face.memory_retention must be 1 hour to 90 days".into()))
    }
}
