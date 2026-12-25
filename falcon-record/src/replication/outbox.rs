//! The outbox the storage layer enqueues replica writes in.

use std::sync::Arc;

use async_trait::async_trait;
use falcon_db::{ReplicationOp, ReplicationRepo};
use falcon_storage::{ReplicaOutbox, StorageError, StorageKey};
use jiff::Timestamp;

/// The database's outbox as the [`ReplicaOutbox`] the storage stack writes.
#[derive(Clone)]
pub struct DbOutbox(Arc<dyn ReplicationRepo>);

impl DbOutbox {
    #[must_use]
    pub fn new(repo: Arc<dyn ReplicationRepo>) -> Self {
        Self(repo)
    }

    async fn enqueue(&self, key: &StorageKey, op: ReplicationOp) -> Result<(), StorageError> {
        self.0
            .enqueue(key.as_str(), op, Timestamp::now())
            .await
            .map_err(|e| StorageError::Outbox(e.to_string()))
    }
}

impl std::fmt::Debug for DbOutbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbOutbox").finish_non_exhaustive()
    }
}

#[async_trait]
impl ReplicaOutbox for DbOutbox {
    async fn copy(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.enqueue(key, ReplicationOp::Copy).await
    }

    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.enqueue(key, ReplicationOp::Delete).await
    }
}
