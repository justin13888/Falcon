//! Face recognition and licence plate reading.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use validator::Validate;

use super::detection::validate_memory_retention;
use super::humantime_serde_compat;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct FaceConfig {
    pub enabled: bool,
    /// Path to the face detector ONNX: SCRFD or RetinaFace, told apart by
    /// the model's output heads. The default is the pinned `scrfd-500m`,
    /// which the image does not ship (adr/0055).
    pub detector_model_path: PathBuf,
    pub detector_model_sha256: Option<String>,
    /// Path to the face embedding ONNX: a 512-d ArcFace. The default is the
    /// pinned `arcface-mbf`, which the image does not ship (adr/0055).
    pub embedder_model_path: PathBuf,
    pub embedder_model_sha256: Option<String>,
    /// Least cosine similarity to an enrolled person that can name them.
    #[validate(range(min = 0.0, max = 1.0))]
    pub match_threshold: f32,
    /// How much more alike to that person than to the next-best one a face
    /// must be to be named (adr/0074).
    #[validate(range(min = 0.0, max = 1.0))]
    pub match_margin: f32,
    /// Below this similarity to everyone enrolled a face is unknown; from
    /// here up to `match_threshold` it cannot be told (adr/0074). A value
    /// above `match_threshold` counts as that threshold.
    #[validate(range(min = 0.0, max = 1.0))]
    pub unknown_threshold: f32,
    /// Usable frames of a person that must agree before they are known or
    /// unknown (adr/0074).
    #[validate(range(min = 1, max = 20))]
    pub match_frames: u32,
    /// Shorter side, in pixels of the analysed frame, below which a face is
    /// seen but not recognised by.
    #[validate(range(min = 0, max = 1000))]
    pub min_face_size: u32,
    /// Sharpness below which a face is seen but not recognised by: the
    /// variance of the Laplacian of its aligned crop.
    #[validate(range(min = 0.0))]
    pub min_sharpness: f32,
    /// Detection confidence below which a face is seen but not recognised
    /// by. `detector_confidence` is what it takes to be seen.
    #[validate(range(min = 0.0, max = 1.0))]
    pub recognition_confidence: f32,
    /// Keep the best view of people who were not recognised, sealed, so that
    /// an administrator can enroll them from it (adr/0074).
    pub memory_enabled: bool,
    /// How long such a face is kept.
    #[serde(with = "humantime_serde_compat")]
    #[validate(custom(function = "validate_memory_retention"))]
    pub memory_retention: Duration,
    /// How many are kept, the newest first.
    #[validate(range(min = 1, max = 1000))]
    pub memory_max_faces: u32,
    /// Minimum face detection confidence.
    #[validate(range(min = 0.0, max = 1.0))]
    pub detector_confidence: f32,
}

impl Default for FaceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            detector_model_path: PathBuf::from("models/scrfd-500m.onnx"),
            detector_model_sha256: None,
            embedder_model_path: PathBuf::from("models/arcface-mbf.onnx"),
            embedder_model_sha256: None,
            match_threshold: 0.55,
            match_margin: 0.1,
            unknown_threshold: 0.3,
            match_frames: 3,
            min_face_size: 40,
            min_sharpness: 30.0,
            recognition_confidence: 0.65,
            memory_enabled: false,
            memory_retention: Duration::from_secs(7 * 24 * 60 * 60),
            memory_max_faces: 500,
            detector_confidence: 0.5,
        }
    }
}

/// `[plates]`: licence plates read on tracked vehicles (adr/0080). Off by
/// default, and with `enabled = false` no model is loaded and no plate is
/// ever stored. It needs object detection, which finds the vehicles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct PlateConfig {
    pub enabled: bool,
    /// Path to the ONNX model that finds the plate on a vehicle. The default
    /// is the pinned `plate-detector`, which the image does not ship.
    pub detector_model_path: PathBuf,
    pub detector_model_sha256: Option<String>,
    /// Path to the ONNX model that reads it. The default is the pinned
    /// `plate-reader`, which the image does not ship.
    pub reader_model_path: PathBuf,
    pub reader_model_sha256: Option<String>,
    /// How sure the reader must be of every character for a read to count.
    #[validate(range(min = 0.0, max = 1.0))]
    pub min_confidence: f32,
    /// Reads of a vehicle that must agree, and be most of those that
    /// counted, before its plate is stored.
    #[validate(range(min = 1, max = 20))]
    pub match_frames: u32,
}

impl Default for PlateConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            detector_model_path: PathBuf::from("models/plate-detector.onnx"),
            detector_model_sha256: None,
            reader_model_path: PathBuf::from("models/plate-reader.onnx"),
            reader_model_sha256: None,
            min_confidence: 0.9,
            match_frames: 3,
        }
    }
}
