//! Error types raised by `falcon-cv`.

use std::path::PathBuf;

use falcon_db::DbError;

#[derive(Debug, thiserror::Error)]
pub enum CvError {
    #[error("model file {path} not found")]
    ModelNotFound { path: PathBuf },

    #[error("model integrity check failed for {path}: expected {expected}, got {actual}")]
    IntegrityFailed {
        path: PathBuf,
        expected: String,
        actual: String,
    },

    #[error(
        "ONNX Runtime shared library `{requested}` not found (searched: {searched}); \
         install onnxruntime 1.22.x and either place it on the loader path or point \
         ORT_DYLIB_PATH at it (operations/deployment.md). Without it the process would \
         abort inside `ort` rather than fail here"
    )]
    OrtRuntimeMissing { requested: String, searched: String },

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
