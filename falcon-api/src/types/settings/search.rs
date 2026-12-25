//! Event search and event description settings.

use falcon_core::{DescriptionConfig, SearchConfig};
use kynos::prelude::*;
use serde::{Deserialize, Serialize};

use super::path;

/// Events searched in words, by a CLIP model that embeds their thumbnails.
/// Off by default.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct SearchSettings {
    pub enabled: bool,
    /// The ONNX model that embeds thumbnails. Another one embeds all of
    /// them anew.
    pub image_model_path: String,
    pub image_model_sha256: Option<String>,
    /// The ONNX model that embeds what is searched for, of the same CLIP.
    pub text_model_path: String,
    pub text_model_sha256: Option<String>,
    /// The text model's byte-pair vocabulary.
    pub vocabulary_path: String,
    pub vocabulary_sha256: Option<String>,
}

/// Events described in a sentence each, by a small model that runs on this
/// server. Experimental: it is often wrong about details, and about dark or
/// small pictures. Off by default.
#[derive(Debug, Clone, Serialize, Deserialize, Schema)]
pub struct DescriptionSettings {
    pub enabled: bool,
    /// The ONNX model that sees the picture. Another one describes only the
    /// events that have no description.
    pub vision_model_path: String,
    pub vision_model_sha256: Option<String>,
    /// The ONNX model that turns tokens into the decoder's input.
    pub embeddings_model_path: String,
    pub embeddings_model_sha256: Option<String>,
    /// The ONNX model that writes the sentence.
    pub decoder_model_path: String,
    pub decoder_model_sha256: Option<String>,
    /// The vocabulary of the three.
    pub vocabulary_path: String,
    pub vocabulary_sha256: Option<String>,
}

impl From<&SearchConfig> for SearchSettings {
    fn from(c: &SearchConfig) -> Self {
        Self {
            enabled: c.enabled,
            image_model_path: path(&c.image_model_path),
            image_model_sha256: c.image_model_sha256.clone(),
            text_model_path: path(&c.text_model_path),
            text_model_sha256: c.text_model_sha256.clone(),
            vocabulary_path: path(&c.vocabulary_path),
            vocabulary_sha256: c.vocabulary_sha256.clone(),
        }
    }
}

impl From<&DescriptionConfig> for DescriptionSettings {
    fn from(c: &DescriptionConfig) -> Self {
        Self {
            enabled: c.enabled,
            vision_model_path: path(&c.vision_model_path),
            vision_model_sha256: c.vision_model_sha256.clone(),
            embeddings_model_path: path(&c.embeddings_model_path),
            embeddings_model_sha256: c.embeddings_model_sha256.clone(),
            decoder_model_path: path(&c.decoder_model_path),
            decoder_model_sha256: c.decoder_model_sha256.clone(),
            vocabulary_path: path(&c.vocabulary_path),
            vocabulary_sha256: c.vocabulary_sha256.clone(),
        }
    }
}
