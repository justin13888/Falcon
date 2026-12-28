//! Tiering a chunk, and deleting one.

use falcon_core::{RecordingMode, RecordingSettings};
use falcon_db::{Chunk, ChunkTier, DeletionReason};
use falcon_storage::StorageKey;
use tracing::{debug, warn};

use super::RetentionSweeper;
use super::sweep::widened;
use crate::error::RecordError;
use crate::schedule::{ChunkFacts, mode_over, tier_for};

/// What became of a chunk retention set out to delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Deletion {
    Deleted,
    /// A retention hold pins it (adr/0066): kept, and no failure.
    Held,
    /// Logged; the next sweep retries it.
    Failed,
}

impl RetentionSweeper {
    /// The tier a sealed chunk earns from its settings, the review items
    /// around it and its neighbours' motion.
    pub(super) async fn decide(
        &self,
        chunk: &Chunk,
        settings: &RecordingSettings,
    ) -> Result<ChunkTier, RecordError> {
        let mode = mode_over(settings, chunk.started_at, chunk.ended_at);
        let event = self.overlaps_event(chunk, settings).await?;
        let motion = chunk.motion
            || (mode == RecordingMode::Motion && !event && {
                let (from, to) = widened(chunk, settings);
                self.chunks
                    .motion_between(chunk.camera_id, from, to)
                    .await?
            });
        Ok(tier_for(ChunkFacts {
            mode,
            event,
            motion,
        }))
    }

    pub(super) async fn overlaps_event(
        &self,
        chunk: &Chunk,
        settings: &RecordingSettings,
    ) -> Result<bool, RecordError> {
        let (from, to) = widened(chunk, settings);
        Ok(self.reviews.overlaps(chunk.camera_id, from, to).await?)
    }

    /// [`Self::delete_one`], logging a failure the next sweep retries.
    pub(super) async fn delete_logged(&self, chunk: &Chunk, reason: DeletionReason) -> Deletion {
        match self.delete_one(chunk, reason).await {
            Ok(true) => Deletion::Deleted,
            Ok(false) => Deletion::Held,
            Err(e) => {
                warn!(
                    error = %e,
                    camera_id = %chunk.camera_id,
                    storage_key = %chunk.storage_key,
                    "failed to delete chunk; will retry next sweep"
                );
                Deletion::Failed
            }
        }
    }

    /// Delete one chunk unless a retention hold pins it: its object, then
    /// its row, which takes its fragment rows with it. A failure between the
    /// two leaves a row whose object is gone, which the next sweep deletes
    /// again (deletes are idempotent). `false` when it is held.
    ///
    /// Every deletion comes through here. The feeds leave held chunks out,
    /// but a slow store can put minutes between listing a chunk and reaching
    /// it, so the hold is looked for again now (adr/0066).
    async fn delete_one(&self, chunk: &Chunk, reason: DeletionReason) -> Result<bool, RecordError> {
        let key = StorageKey::new(chunk.storage_key.clone())?;
        if self.chunks.is_held(&chunk.storage_key).await? {
            debug!(storage_key = %chunk.storage_key, "chunk is held; not deleting it");
            return Ok(false);
        }
        self.storage.delete(&key).await?;
        self.chunks.delete(&chunk.storage_key, Some(reason)).await?;
        Ok(true)
    }
}
