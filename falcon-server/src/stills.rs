//! Where still frames are kept (adr/0065): the [`StillStore`] port over the
//! chunk store, which seals each one under its camera's data key whenever
//! footage is, and the `stills` table.

#[cfg(test)]
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use falcon_core::{PortError, StillRow, StillStore};
use falcon_db::StillRepo;
use falcon_storage::{ChunkStore, ContentType, StorageError, StorageKey};
use tracing::warn;

pub(crate) struct MediaStills {
    media: Arc<ChunkStore>,
    rows: Arc<dyn StillRepo>,
}

fn key_of(still: &StillRow) -> Result<StorageKey, PortError> {
    StorageKey::new(still.storage_key.clone()).map_err(PortError::new)
}

impl MediaStills {
    pub(crate) fn new(media: Arc<ChunkStore>, rows: Arc<dyn StillRepo>) -> Self {
        Self { media, rows }
    }

    /// Take back a still whose object could not be written. What cannot be
    /// taken back now keeps its row, which retention works from.
    async fn forget(&self, still: &StillRow, key: &StorageKey) {
        let undone = match self.media.storage().delete(key).await {
            Ok(()) => self.rows.delete(still.id).await.map_err(PortError::new),
            Err(e) => Err(PortError::new(e)),
        };
        if let Err(e) = undone {
            warn!(storage_key = %key, error = %e, "unstored still left for retention to delete");
        }
    }
}

#[async_trait]
impl StillStore for MediaStills {
    async fn put(&self, still: &StillRow, jpeg: Bytes) -> Result<(), PortError> {
        let key = key_of(still)?;
        // The row first: an object without one would never be deleted.
        self.rows.insert(still).await.map_err(PortError::new)?;
        let stored = self
            .media
            .put_object(&key, still.camera_id, jpeg, ContentType::new("image/jpeg"))
            .await;
        if let Err(e) = stored {
            self.forget(still, &key).await;
            return Err(PortError::new(e));
        }
        Ok(())
    }

    async fn open(&self, still: &StillRow) -> Result<Option<Bytes>, PortError> {
        let key = key_of(still)?;
        match self.media.get_object(&key, still.camera_id).await {
            Ok(jpeg) => Ok(Some(jpeg)),
            Err(StorageError::NotFound { .. }) => Ok(None),
            // With fallbacks a missing object fails as every store failing.
            Err(e) => match self.media.storage().head(&key).await {
                Ok(None) => Ok(None),
                _ => Err(PortError::new(e)),
            },
        }
    }
}
