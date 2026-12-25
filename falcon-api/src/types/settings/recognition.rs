//! Face recognition and licence plate settings.

use std::path::PathBuf;

use falcon_core::{FaceConfig, PlateConfig};
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use super::{duration, narrow, path, seconds, wide};

/// Face recognition.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct FaceSettings {
    pub enabled: bool,
    pub detector_model_path: String,
    pub detector_model_sha256: Option<String>,
    pub embedder_model_path: String,
    pub embedder_model_sha256: Option<String>,
    /// Least cosine similarity to an enrolled person that can name them,
    /// 0 to 1.
    pub match_threshold: f64,
    /// How much more alike to that person than to the next-best one a face
    /// must be to be named, 0 to 1.
    pub match_margin: f64,
    /// Below this similarity to everyone enrolled a face is unknown; from
    /// here up to `match_threshold` it cannot be told. 0 to 1.
    pub unknown_threshold: f64,
    /// Usable frames of a person that must agree before they are known or
    /// unknown, 1 to 20.
    pub match_frames: u32,
    /// Shorter side in pixels below which a face is seen but not recognised
    /// by, up to 1000.
    pub min_face_size: u32,
    /// Sharpness below which a face is seen but not recognised by; 0 takes
    /// any.
    pub min_sharpness: f64,
    /// Detection confidence below which a face is seen but not recognised
    /// by, 0 to 1.
    pub recognition_confidence: f64,
    /// Keep the best view of people who were not recognised, sealed under
    /// the master key, for administrators to enroll them from. Off deletes
    /// what was kept.
    pub memory_enabled: bool,
    /// How long such a face is kept, 1 hour to 90 days.
    pub memory_retention_seconds: f64,
    /// How many are kept, the newest first; 1 to 1000.
    pub memory_max_faces: u32,
    /// Minimum face detection confidence, 0 to 1.
    pub detector_confidence: f64,
}

/// Licence plates of tracked vehicles, kept only as long as the footage they
/// were read from. Off by default; needs object detection.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct PlateSettings {
    pub enabled: bool,
    pub detector_model_path: String,
    pub detector_model_sha256: Option<String>,
    pub reader_model_path: String,
    pub reader_model_sha256: Option<String>,
    /// How sure the reader must be of every character for a read to count,
    /// 0 to 1.
    pub min_confidence: f64,
    /// Reads of a vehicle that must agree before its plate is stored, 1 to
    /// 20.
    pub match_frames: u32,
}

impl From<&FaceConfig> for FaceSettings {
    fn from(c: &FaceConfig) -> Self {
        Self {
            enabled: c.enabled,
            detector_model_path: path(&c.detector_model_path),
            detector_model_sha256: c.detector_model_sha256.clone(),
            embedder_model_path: path(&c.embedder_model_path),
            embedder_model_sha256: c.embedder_model_sha256.clone(),
            match_threshold: wide(c.match_threshold),
            match_margin: wide(c.match_margin),
            unknown_threshold: wide(c.unknown_threshold),
            match_frames: c.match_frames,
            min_face_size: c.min_face_size,
            min_sharpness: wide(c.min_sharpness),
            recognition_confidence: wide(c.recognition_confidence),
            memory_enabled: c.memory_enabled,
            memory_retention_seconds: seconds(c.memory_retention),
            memory_max_faces: c.memory_max_faces,
            detector_confidence: wide(c.detector_confidence),
        }
    }
}

impl FaceSettings {
    pub(super) fn into_config(self) -> Result<FaceConfig, String> {
        Ok(FaceConfig {
            enabled: self.enabled,
            detector_model_path: PathBuf::from(self.detector_model_path),
            detector_model_sha256: self.detector_model_sha256,
            embedder_model_path: PathBuf::from(self.embedder_model_path),
            embedder_model_sha256: self.embedder_model_sha256,
            match_threshold: narrow(self.match_threshold),
            match_margin: narrow(self.match_margin),
            unknown_threshold: narrow(self.unknown_threshold),
            match_frames: self.match_frames,
            min_face_size: self.min_face_size,
            min_sharpness: narrow(self.min_sharpness),
            recognition_confidence: narrow(self.recognition_confidence),
            memory_enabled: self.memory_enabled,
            memory_retention: duration(
                "face.memory_retention_seconds",
                self.memory_retention_seconds,
            )?,
            memory_max_faces: self.memory_max_faces,
            detector_confidence: narrow(self.detector_confidence),
        })
    }
}

impl From<&PlateConfig> for PlateSettings {
    fn from(c: &PlateConfig) -> Self {
        Self {
            enabled: c.enabled,
            detector_model_path: path(&c.detector_model_path),
            detector_model_sha256: c.detector_model_sha256.clone(),
            reader_model_path: path(&c.reader_model_path),
            reader_model_sha256: c.reader_model_sha256.clone(),
            min_confidence: wide(c.min_confidence),
            match_frames: c.match_frames,
        }
    }
}
