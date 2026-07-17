//! Error types for `falcon-stream`.

use falcon_db::DbError;
use falcon_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    #[error("camera ingest failed: {0}")]
    Ingest(String),

    #[error("muxer failed: {0}")]
    Muxer(String),

    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("database error: {0}")]
    Database(#[from] DbError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("camera disconnected: {0}")]
    Disconnected(String),

    #[error("rtsp {phase} timed out after {after:?}")]
    Timeout {
        /// Which step timed out: `describe`, `setup`, `play`, or `read`.
        phase: &'static str,
        after: std::time::Duration,
    },

    #[error("invalid frame: {0}")]
    InvalidFrame(&'static str),

    #[error("retina rtsp error: {0}")]
    Rtsp(String),

    #[error("shutdown requested")]
    Shutdown,
}
