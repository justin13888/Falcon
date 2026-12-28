//! One camera's sweep: tier its chunks, then expire them.

use std::collections::VecDeque;
use std::time::Duration;

use falcon_core::{CameraId, RecordingSettings};
use falcon_db::{Chunk, ChunkTier, DeletionReason};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;

use super::delete::Deletion;
use super::quota::spend;
use super::{RetentionSweeper, SweepReport};
use crate::error::RecordError;
use crate::schedule::keep_for;

/// `at` minus `by`, saturating at the earliest timestamp.
pub(super) fn before(at: Timestamp, by: Duration) -> Timestamp {
    SignedDuration::try_from(by)
        .ok()
        .and_then(|d| at.checked_sub(d).ok())
        .unwrap_or(Timestamp::MIN)
}

/// `at` plus `by`, saturating at the latest timestamp.
pub(super) fn after(at: Timestamp, by: Duration) -> Timestamp {
    SignedDuration::try_from(by)
        .ok()
        .and_then(|d| at.checked_add(d).ok())
        .unwrap_or(Timestamp::MAX)
}

/// The span around a chunk whose events and motion keep it: footage within
/// the post-roll after an event or motion, or within the pre-roll before
/// one.
pub(super) fn widened(chunk: &Chunk, settings: &RecordingSettings) -> (Timestamp, Timestamp) {
    (
        before(
            chunk.started_at,
            Duration::from_secs(u64::from(settings.post_roll_seconds)),
        ),
        after(
            chunk.ended_at,
            Duration::from_secs(u64::from(settings.pre_roll_seconds)),
        ),
    )
}

/// Put a chunk the quota just promoted to `event` back into the rest of
/// its batch where `list_quota_candidates` would now rank it: before the
/// first listed event that ended after it. The batch is a prefix of that
/// order, so where no listed event ended after it, it belongs at the end
/// only if the batch held every candidate (`complete`); otherwise an
/// unlisted event may precede it, and it is left for the next listing.
pub(super) fn requeue_promoted(queue: &mut VecDeque<Chunk>, promoted: Chunk, complete: bool) {
    let after = queue
        .iter()
        .position(|c| c.tier == ChunkTier::Event && c.ended_at > promoted.ended_at);
    match after {
        Some(i) => queue.insert(i, promoted),
        None if complete => queue.push_back(promoted),
        None => {}
    }
}

impl RetentionSweeper {
    pub(super) async fn sweep_camera(
        &self,
        camera_id: CameraId,
        settings: &RecordingSettings,
        now: Timestamp,
        budget: &mut u32,
        report: &mut SweepReport,
    ) -> Result<(), RecordError> {
        // 1. Tier what has waited out the decision delay.
        let pending = self
            .chunks
            .list_sealed_in_tier(
                camera_id,
                ChunkTier::Pending,
                before(now, self.config.decision_delay),
                *budget,
            )
            .await?;
        spend(budget, pending.len());
        for chunk in pending {
            let tier = self.decide(&chunk, settings).await?;
            self.chunks.set_tier(&chunk.storage_key, tier).await?;
            report.tiered += 1;
            counter!("falcon_retention_tiered_total", "tier" => tier.as_str()).increment(1);
            if tier == ChunkTier::Discard
                && self.delete_logged(&chunk, DeletionReason::Discarded).await == Deletion::Deleted
            {
                counter!("falcon_retention_deleted_total").increment(1);
                report.deleted += 1;
            }
        }

        // 2. Expire each tier past its window, oldest first.
        for tier in [ChunkTier::Discard, ChunkTier::Continuous, ChunkTier::Event] {
            let Some(age) = keep_for(settings, tier).age() else {
                continue;
            };
            if *budget == 0 {
                return Ok(());
            }
            let expired = self
                .chunks
                .list_sealed_in_tier(camera_id, tier, before(now, age), *budget)
                .await?;
            spend(budget, expired.len());
            let reason = match tier {
                ChunkTier::Discard => DeletionReason::Discarded,
                _ => DeletionReason::Expired,
            };
            for chunk in expired {
                // An event reported since the chunk was tiered keeps it as
                // event footage instead (adr/0066).
                if tier != ChunkTier::Event && self.overlaps_event(&chunk, settings).await? {
                    self.chunks
                        .set_tier(&chunk.storage_key, ChunkTier::Event)
                        .await?;
                    report.promoted += 1;
                    continue;
                }
                if self.delete_logged(&chunk, reason).await == Deletion::Deleted {
                    counter!("falcon_retention_deleted_total").increment(1);
                    report.deleted += 1;
                }
            }
        }

        // 3. The quota: oldest non-event footage first, then events.
        if settings.quota_bytes > 0 {
            self.enforce_quota(camera_id, settings, budget, report)
                .await?;
        }
        Ok(())
    }
}
