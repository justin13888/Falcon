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

    /// A stream-supplied media parameter cannot be represented in the fMP4
    /// boxes the muxer writes — the 16.16 fixed-point fields (`tkhd`
    /// width/height, the audio sample entry's `samplerate`) hold at most
    /// 65535. Left unguarded, `value << 16` silently wraps and the init
    /// segment lies to every player; the muxer refuses instead
    /// (stream/recording.md "Audio track").
    #[error(
        "{field} {value} exceeds the fMP4 16.16 fixed-point range (max 65535); \
         refusing to write a wrapped init segment"
    )]
    UnrepresentableParameter { field: &'static str, value: u32 },

    #[error("retina rtsp error: {0}")]
    Rtsp(String),

    #[error("shutdown requested")]
    Shutdown,
}
