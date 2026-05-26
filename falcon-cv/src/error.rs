//! Error types raised by `falcon-cv`.

use std::path::PathBuf;

use falcon_db::DbError;

#[derive(Debug, thiserror::Error)]
pub enum CvError {
    #[error("model file {path} not found")]
    ModelNotFound { path: PathBuf },

    #[error("failed to load model {path}: {source}")]
    LoadModel {
        path: PathBuf,
        #[source]
        source: anyhow::Error,
    },

    #[error("model integrity check failed for {path}: expected {expected}, got {actual}")]
    IntegrityFailed {
        path: PathBuf,
        expected: String,
        actual: String,
    },

    #[error("ort runtime error: {0}")]
    Ort(#[from] ort::Error),

    #[error("image decode failed: {0}")]
    Image(#[from] image::ImageError),

    #[error("input dimensions {width}x{height} unsupported")]
    InvalidDimensions { width: u32, height: u32 },

    #[error("nal decoding failed: {0}")]
    NalDecode(&'static str),

    #[error("detection scheduler: {0}")]
    Scheduler(String),

    #[error("database error: {0}")]
    Database(#[from] DbError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
