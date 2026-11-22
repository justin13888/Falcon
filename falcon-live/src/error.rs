//! Errors raised while serving live and recorded footage.

use falcon_db::DbError;
use falcon_storage::StorageError;

#[derive(Debug, thiserror::Error)]
pub enum LiveError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("database error: {0}")]
    Database(#[from] DbError),
}
