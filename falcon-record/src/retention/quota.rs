//! One camera's byte quota.

use std::collections::VecDeque;

use falcon_core::{CameraId, RecordingSettings};
use falcon_db::{ChunkTier, DeletionReason};
use metrics::counter;

use super::delete::Deletion;
use super::sweep::requeue_promoted;
use super::{RetentionSweeper, SweepReport};
use crate::error::RecordError;

/// Chunks fetched per quota batch.
const QUOTA_BATCH: u32 = 16;

/// Take `n` from the sweep's budget.
pub(super) fn spend(budget: &mut u32, n: usize) {
    *budget = budget.saturating_sub(u32::try_from(n).unwrap_or(u32::MAX));
}

impl RetentionSweeper {
    /// Delete the camera's quota candidates until its tiered bytes fit
    /// `quota`, or the budget runs out. A chunk awaiting its tier is
    /// neither counted nor deleted: the review items that decide it may not
    /// be reported yet, so it waits for tiering like any other. A held
    /// chunk is counted but not deleted (adr/0066). A non-event
    /// chunk a review item reported since its tiering overlaps is promoted
    /// to `event` instead, as at expiry (adr/0066), and re-ranked with the
    /// other events by age within the batch already listed
    /// ([`requeue_promoted`]), so promotions cost no extra listing.
    ///
    /// The budget is spent per chunk listed, as at expiry: a promoted chunk
    /// may be visited twice in its batch, so a sweep visits at most twice
    /// its budget and reads at most its budget in rows.
    pub(super) async fn enforce_quota(
        &self,
        camera_id: CameraId,
        settings: &RecordingSettings,
        budget: &mut u32,
        report: &mut SweepReport,
    ) -> Result<(), RecordError> {
        let quota = settings.quota_bytes;
        let mut used = self.chunks.tiered_bytes(camera_id).await?;
        while used > quota && *budget > 0 {
            let limit = QUOTA_BATCH.min(*budget);
            let batch = self.chunks.list_quota_candidates(camera_id, limit).await?;
            if batch.is_empty() {
                return Ok(());
            }
            let complete = batch.len() < usize::try_from(limit).unwrap_or(usize::MAX);
            spend(budget, batch.len());
            let mut queue = VecDeque::from(batch);
            while let Some(mut chunk) = queue.pop_front() {
                if used <= quota {
                    return Ok(());
                }
                if chunk.tier != ChunkTier::Event && self.overlaps_event(&chunk, settings).await? {
                    // Now ranked with the events; still counted.
                    self.chunks
                        .set_tier(&chunk.storage_key, ChunkTier::Event)
                        .await?;
                    report.promoted += 1;
                    chunk.tier = ChunkTier::Event;
                    requeue_promoted(&mut queue, chunk, complete);
                    continue;
                }
                match self.delete_logged(&chunk, DeletionReason::Quota).await {
                    Deletion::Deleted => {}
                    // Held since it was listed; still counted, and not
                    // listed again.
                    Deletion::Held => continue,
                    // It would be listed first again; the next sweep
                    // retries it.
                    Deletion::Failed => return Ok(()),
                }
                used = used.saturating_sub(chunk.size_bytes);
                counter!("falcon_retention_quota_deleted_total",
                    "camera" => camera_id.to_string())
                .increment(1);
                report.deleted += 1;
            }
        }
        Ok(())
    }
}
