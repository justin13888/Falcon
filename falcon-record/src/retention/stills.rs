//! Retention of still frames (adr/0065): the part of a sweep that keeps
//! snapshots and thumbnails as long as their camera's event footage and
//! previews as long as the footage they show. A retention hold (adr/0064)
//! keeps its event's stills, and its footage's previews with the footage.

use falcon_core::{CameraId, RecordingSettings, StillRow};
use falcon_db::{ChunkTier, StillRepo};
use falcon_storage::{Storage, StorageKey};
use jiff::Timestamp;
use metrics::counter;
use tracing::warn;

use super::{RetentionSweeper, before};
use crate::error::RecordError;
use crate::schedule::keep_for;

/// Snapshots and thumbnails deleted per camera per sweep: more than a
/// camera's review items make in the five minutes between sweeps, and a
/// limit of its own, so one camera's backlog delays no other's.
const EVENT_STILLS_PER_SWEEP: u32 = 200;

impl RetentionSweeper {
    /// Delete the stills `now` leaves nothing to keep for, returning how
    /// many went. Runs after the footage pass, so a preview goes in the
    /// sweep that deletes the last of its footage.
    pub(super) async fn sweep_stills(
        &self,
        stills: &dyn StillRepo,
        cameras: &[(CameraId, RecordingSettings)],
        now: Timestamp,
    ) -> Result<usize, RecordError> {
        let mut deleted = 0;
        for (camera_id, settings) in cameras {
            let Some(age) = keep_for(settings, ChunkTier::Event).age() else {
                continue;
            };
            let expired = stills
                .list_event_stills(*camera_id, before(now, age), EVENT_STILLS_PER_SWEEP)
                .await?;
            for still in expired {
                // Asked again, as for a chunk: a hold may have come since.
                if !stills.is_held(still.id).await? {
                    deleted += self.delete_stills(stills, vec![still]).await;
                }
            }
        }
        // Footage reaches the database after the frames analysis saw, so
        // neither is judged before a chunk would be.
        let settled = before(now, self.config.decision_delay);
        let limit = self.config.budget(cameras.len());
        let bare = stills.list_previews_without_footage(settled, limit).await?;
        deleted += self.delete_stills(stills, bare).await;
        let ownerless = stills.list_without_camera(settled, limit).await?;
        deleted += self.delete_stills(stills, ownerless).await;
        Ok(deleted)
    }

    /// Delete each still's object, then its row. A failure is logged and
    /// leaves the row for the next sweep.
    async fn delete_stills(&self, stills: &dyn StillRepo, due: Vec<StillRow>) -> usize {
        let mut deleted = 0;
        for still in due {
            match delete_still(self.storage.as_ref(), stills, &still).await {
                Ok(()) => {
                    counter!("falcon_retention_stills_deleted_total",
                        "kind" => still.kind.as_str())
                    .increment(1);
                    deleted += 1;
                }
                Err(e) => warn!(
                    error = %e,
                    camera_id = %still.camera_id,
                    storage_key = %still.storage_key,
                    "failed to delete still; will retry next sweep"
                ),
            }
        }
        deleted
    }
}

async fn delete_still(
    storage: &dyn Storage,
    stills: &dyn StillRepo,
    still: &StillRow,
) -> Result<(), RecordError> {
    storage
        .delete(&StorageKey::new(still.storage_key.clone())?)
        .await?;
    stills.delete(still.id).await?;
    Ok(())
}
