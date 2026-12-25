//! Errors raised by the recording subsystem: the stream's own failures plus
//! the storage and database work recording adds.

use falcon_db::DbError;
use falcon_media::StreamError;
use falcon_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    /// The media stream failed: ingest, muxing, a motion gate.
    #[error(transparent)]
    Stream(#[from] StreamError),

    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("database error: {0}")]
    Database(#[from] DbError),

    #[error("writing a chunk's index: {0}")]
    Index(#[from] serde_json::Error),
}
