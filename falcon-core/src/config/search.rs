//! `[search]`: events searched in words (adr/0081).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use validator::Validate;

/// `[search]`: events searched in words, by CLIP (adr/0081). Off by default,
/// and with `enabled = false` no model is loaded and no picture is embedded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct SearchConfig {
    pub enabled: bool,
    /// Path to the ONNX model that embeds thumbnails. The default is the
    /// pinned `clip-image`, which the image does not ship. Another model
    /// embeds every thumbnail anew.
    pub image_model_path: PathBuf,
    pub image_model_sha256: Option<String>,
    /// Path to the ONNX model that embeds what is searched for, of the same
    /// CLIP as the image model. The default is the pinned `clip-text`.
    pub text_model_path: PathBuf,
    pub text_model_sha256: Option<String>,
    /// Path to the text model's byte-pair vocabulary. The default is the
    /// pinned `clip-vocabulary`.
    pub vocabulary_path: PathBuf,
    pub vocabulary_sha256: Option<String>,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            image_model_path: PathBuf::from("models/clip-image.onnx"),
            image_model_sha256: None,
            text_model_path: PathBuf::from("models/clip-text.onnx"),
            text_model_sha256: None,
            vocabulary_path: PathBuf::from("models/clip-vocabulary.txt"),
            vocabulary_sha256: None,
        }
    }
}
