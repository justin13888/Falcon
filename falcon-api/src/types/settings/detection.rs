//! Object detection settings.

use std::path::PathBuf;

use falcon_core::DetectionConfig;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use super::{duration, narrow, path, seconds, wide};

/// Which ONNX Runtime execution provider runs the object, face and sound
/// models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Schema)]
#[serde(rename_all = "lowercase")]
pub enum ExecutionProvider {
    /// OpenVINO when the runtime offers it, else the CPU.
    Auto,
    /// OpenVINO only.
    Openvino,
    /// The CPU only.
    Cpu,
}

/// Object detection.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct DetectionSettings {
    pub enabled: bool,
    /// Frames a second each camera's analysis stream is sampled at, 0.5 to
    /// 30.
    pub analysis_fps: f64,
    /// Analysis lag past which a camera's results are late and it is
    /// sampled less often, until they come within half of this again; 0.1
    /// to 10.
    pub analysis_lag_threshold_seconds: f64,
    /// Rate that sampling is never lowered below, 0.5 to 30; at or above
    /// `analysis_fps` it is never lowered.
    pub analysis_fps_floor: f64,
    /// The detector ONNX model, as a path on the server.
    pub model_path: String,
    /// Lowercase hex SHA-256 the model must match.
    pub model_sha256: Option<String>,
    /// The model's square input side: 160 to 1280, a multiple of 32.
    pub input_size: u32,
    pub execution_provider: ExecutionProvider,
    /// OpenVINO `device_type`: `CPU`, `GPU` or `AUTO`.
    pub openvino_device: String,
    /// Cores for inference, up to 256; 0 is every core but one.
    pub inference_threads: u32,
    /// Most regions, across cameras, run as one inference batch, 1 to 32.
    pub max_batch: u32,
    /// Most regions, around tracked objects and motion, one frame submits to
    /// inference, 1 to 16; more are merged until this many remain.
    pub max_regions_per_frame: u32,
    /// Rows a frame is averaged down to for motion, 50 to 720.
    pub motion_frame_height: u32,
    /// Ask for a larger luma change in a contrasty scene.
    pub motion_contrast_normalization: bool,
    /// Time without motion reports while the background is learnt, at the
    /// start and after a lighting change; up to 60.
    pub motion_calibration_seconds: f64,
    /// Share of the frame that changes at once when a light is switched,
    /// 0.1 to 1.
    pub motion_lightswitch_fraction: f64,
    /// Time after which change that stays put is background; 1 to 3600.
    pub motion_static_time_seconds: f64,
    /// Consecutive frames motion found in the picture must last before
    /// inference looks at it, 1 to 30. Objects already tracked are looked
    /// for without it.
    pub motion_min_frames: u32,
    /// Median confidence, over its latest detections, a tracked object needs
    /// to be reported, 0 to 1.
    pub confidence_threshold: f64,
    /// Debounce per camera and label.
    pub event_debounce_seconds: f64,
    /// Quiet time that closes a review item; at least 1.
    pub review_gap_seconds: f64,
    /// Decode failures in a row before a camera's analysis degrades; 0
    /// never degrades.
    pub decode_failure_threshold: u32,
    /// Detection, face and sound rows each retry queue holds while the
    /// database is down; past it the oldest is dropped.
    pub write_retry_capacity: u32,
    /// Age after which a held row is dropped.
    pub write_retry_max_age_seconds: f64,
}

impl From<falcon_core::ExecutionProvider> for ExecutionProvider {
    fn from(p: falcon_core::ExecutionProvider) -> Self {
        match p {
            falcon_core::ExecutionProvider::Auto => Self::Auto,
            falcon_core::ExecutionProvider::Openvino => Self::Openvino,
            falcon_core::ExecutionProvider::Cpu => Self::Cpu,
        }
    }
}

impl From<ExecutionProvider> for falcon_core::ExecutionProvider {
    fn from(p: ExecutionProvider) -> Self {
        match p {
            ExecutionProvider::Auto => Self::Auto,
            ExecutionProvider::Openvino => Self::Openvino,
            ExecutionProvider::Cpu => Self::Cpu,
        }
    }
}

impl From<&DetectionConfig> for DetectionSettings {
    fn from(c: &DetectionConfig) -> Self {
        Self {
            enabled: c.enabled,
            analysis_fps: wide(c.analysis_fps),
            analysis_lag_threshold_seconds: seconds(c.analysis_lag_threshold),
            analysis_fps_floor: wide(c.analysis_fps_floor),
            model_path: path(&c.model_path),
            model_sha256: c.model_sha256.clone(),
            input_size: c.input_size,
            execution_provider: c.execution_provider.into(),
            openvino_device: c.openvino_device.clone(),
            inference_threads: c.inference_threads,
            max_batch: c.max_batch,
            max_regions_per_frame: c.max_regions_per_frame,
            motion_frame_height: c.motion_frame_height,
            motion_contrast_normalization: c.motion_contrast_normalization,
            motion_calibration_seconds: seconds(c.motion_calibration),
            motion_lightswitch_fraction: wide(c.motion_lightswitch_fraction),
            motion_static_time_seconds: seconds(c.motion_static_time),
            motion_min_frames: c.motion_min_frames,
            confidence_threshold: wide(c.confidence_threshold),
            event_debounce_seconds: seconds(c.event_debounce),
            review_gap_seconds: seconds(c.review_gap),
            decode_failure_threshold: c.decode_failure_threshold,
            write_retry_capacity: c.write_retry_capacity,
            write_retry_max_age_seconds: seconds(c.write_retry_max_age),
        }
    }
}

impl DetectionSettings {
    pub(super) fn into_config(self) -> Result<DetectionConfig, String> {
        Ok(DetectionConfig {
            enabled: self.enabled,
            analysis_fps: narrow(self.analysis_fps),
            analysis_lag_threshold: duration(
                "detection.analysis_lag_threshold_seconds",
                self.analysis_lag_threshold_seconds,
            )?,
            analysis_fps_floor: narrow(self.analysis_fps_floor),
            model_path: PathBuf::from(self.model_path),
            model_sha256: self.model_sha256,
            input_size: self.input_size,
            execution_provider: self.execution_provider.into(),
            openvino_device: self.openvino_device,
            inference_threads: self.inference_threads,
            max_batch: self.max_batch,
            max_regions_per_frame: self.max_regions_per_frame,
            motion_frame_height: self.motion_frame_height,
            motion_contrast_normalization: self.motion_contrast_normalization,
            motion_calibration: duration(
                "detection.motion_calibration_seconds",
                self.motion_calibration_seconds,
            )?,
            motion_lightswitch_fraction: narrow(self.motion_lightswitch_fraction),
            motion_static_time: duration(
                "detection.motion_static_time_seconds",
                self.motion_static_time_seconds,
            )?,
            motion_min_frames: self.motion_min_frames,
            confidence_threshold: narrow(self.confidence_threshold),
            event_debounce: duration(
                "detection.event_debounce_seconds",
                self.event_debounce_seconds,
            )?,
            review_gap: duration("detection.review_gap_seconds", self.review_gap_seconds)?,
            decode_failure_threshold: self.decode_failure_threshold,
            write_retry_capacity: self.write_retry_capacity,
            write_retry_max_age: duration(
                "detection.write_retry_max_age_seconds",
                self.write_retry_max_age_seconds,
            )?,
        })
    }
}
