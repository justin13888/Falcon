//! `[descriptions]`: events described in a sentence (adr/0083).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use validator::Validate;

/// `[descriptions]`: events described in a sentence each, by SmolVLM
/// (adr/0083). Experimental and off by default, and with `enabled = false`
/// no model is loaded and nothing is described.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Validate)]
#[serde(deny_unknown_fields, default)]
pub struct DescriptionConfig {
    pub enabled: bool,
    /// Path to the ONNX model that sees the picture. The default is the
    /// pinned `smolvlm-vision`, which the image does not ship.
    pub vision_model_path: PathBuf,
    pub vision_model_sha256: Option<String>,
    /// Path to the ONNX model that turns tokens into the decoder's input.
    /// The default is the pinned `smolvlm-embeddings`.
    pub embeddings_model_path: PathBuf,
    pub embeddings_model_sha256: Option<String>,
    /// Path to the ONNX model that writes the sentence. The default is the
    /// pinned `smolvlm-decoder`.
    pub decoder_model_path: PathBuf,
    pub decoder_model_sha256: Option<String>,
    /// Path to the model's vocabulary. The default is the pinned
    /// `smolvlm-vocabulary`.
    pub vocabulary_path: PathBuf,
    pub vocabulary_sha256: Option<String>,
}

impl Default for DescriptionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            vision_model_path: PathBuf::from("models/smolvlm-vision.onnx"),
            vision_model_sha256: None,
            embeddings_model_path: PathBuf::from("models/smolvlm-embeddings.onnx"),
            embeddings_model_sha256: None,
            decoder_model_path: PathBuf::from("models/smolvlm-decoder.onnx"),
            decoder_model_sha256: None,
            vocabulary_path: PathBuf::from("models/smolvlm-vocabulary.json"),
            vocabulary_sha256: None,
        }
    }
}
