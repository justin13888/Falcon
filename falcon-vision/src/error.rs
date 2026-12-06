//! Error types raised by `falcon-vision`.

use std::path::PathBuf;

use falcon_core::PortError;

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

    /// The configured execution provider cannot run (adr/0012).
    #[error("execution provider unavailable: {0}")]
    ProviderUnavailable(String),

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

    /// A port adapter (the database, in production) failed
    /// (adr/0029-crate-topology.pkl).
    #[error("persistence error: {0}")]
    Persistence(#[from] PortError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
