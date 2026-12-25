//! Retention sweeper (adr/0066): tiers each camera's sealed chunks by its
//! recording settings, deletes whole chunks whose tier's day window has
//! passed, and enforces each camera's byte quota; plus the eviction loop
//! (`eviction`) that keeps recording alive when the store fills up. Only
//! sealed chunks are ever deleted: an open chunk is still being written. A
//! chunk a retention hold pins is never deleted, by any of these. The
//! motion-activity rows go with the chunks they describe (adr/0070), and
//! licence plates with the segments they were read from (adr/0080).

mod eviction;
mod policies;
mod stills;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use falcon_core::{CameraId, RecordingMode, RecordingSettings};
use falcon_db::{ActivityRepo, Chunk, ChunkRepo, ChunkTier, DetectionRepo, ReviewRepo, StillRepo};
use falcon_storage::{Storage, StorageKey, StoreIdentities};
use jiff::{SignedDuration, Timestamp};
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

pub use self::eviction::EvictionConfig;
use self::eviction::StoreLimit;
pub use self::policies::{CameraRecordingPolicies, RecordingPolicies, StaticPolicies};
use crate::error::RecordError;
use crate::schedule::{ChunkFacts, keep_for, mode_over, tier_for};

/// The shortest time a sealed chunk waits before it is tiered, so the
/// review items around it, and its neighbours' motion marks, have been
/// reported (adr/0044).
const MIN_DECISION_DELAY: Duration = Duration::from_secs(600);
/// Chunks fetched per quota batch.
const QUOTA_BATCH: u32 = 16;

/// Tunables for the sweeper.
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    /// How often to run a sweep.
    pub sweep_interval: Duration,
    /// The least a sweep's budget is: chunks tiered or deleted per sweep,
    /// shared across all cameras.
    pub min_per_sweep: u32,
    /// The budget each swept camera adds, so the budget grows with the
    /// fleet: [`Self::budget`].
    pub per_camera_per_sweep: u32,
    /// How long ago a sealed chunk must have ended before it is tiered.
    pub decision_delay: Duration,
}

impl RetentionConfig {
    /// The production tunables (adr/0053): a sweep every 5 minutes, a
    /// decision delay of 10 minutes or two chunk lengths, whichever is
    /// longer, and a budget of at least 200 chunks a sweep that grows by
    /// four sweep intervals' worth of chunks per camera. A chunk costs the
    /// budget twice, once to tier it and once to delete it, so a fleet's
    /// steady state spends half its budget and a backlog drains at the
    /// same rate again.
    #[must_use]
    pub fn new(chunk_duration: Duration) -> Self {
        let sweep_interval = Duration::from_secs(300);
        let per_interval = sweep_interval
            .as_millis()
            .div_ceil(chunk_duration.as_millis().max(1));
        Self {
            sweep_interval,
            min_per_sweep: 200,
            per_camera_per_sweep: u32::try_from(per_interval.saturating_mul(4)).unwrap_or(u32::MAX),
            decision_delay: MIN_DECISION_DELAY.max(chunk_duration.saturating_mul(2)),
        }
    }

    /// The chunks a sweep over `cameras` cameras may tier or delete.
    #[must_use]
    pub fn budget(&self, cameras: usize) -> u32 {
        let fleet = u32::try_from(cameras)
            .unwrap_or(u32::MAX)
            .saturating_mul(self.per_camera_per_sweep);
        self.min_per_sweep.max(fleet)
    }
}

/// What became of a chunk retention set out to delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deletion {
    Deleted,
    /// A retention hold pins it (adr/0064): kept, and no failure.
    Held,
    /// Logged; the next sweep retries it.
    Failed,
}

/// What one sweep did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Pending chunks given a tier.
    pub tiered: usize,
    /// Chunks deleted: discarded, past their tier's window, or over quota.
    pub deleted: usize,
    /// Non-event chunks found to overlap a review item at expiry or under
    /// the quota and kept as event footage instead.
    pub promoted: usize,
    /// Still frames deleted (adr/0065).
    pub stills: usize,
    /// Motion-activity rows deleted for having no footage (adr/0070). Those
    /// that go with a chunk are not counted.
    pub activity: u64,
    /// Licence plates deleted for having no footage (adr/0080).
    pub plates: u64,
}

pub struct RetentionSweeper {
    config: RetentionConfig,
    policies: Arc<dyn RecordingPolicies>,
    storage: Arc<dyn Storage>,
    chunks: Arc<dyn ChunkRepo>,
    reviews: Arc<dyn ReviewRepo>,
    stills: Option<Arc<dyn StillRepo>>,
    activity: Option<Arc<dyn ActivityRepo>>,
    plates: Option<Arc<dyn DetectionRepo>>,
    /// What eviction keeps room under; none, and it never runs.
    limits: Vec<StoreLimit>,
    /// The stores behind `storage`, checked before each deleting pass.
    identities: StoreIdentities,
    /// The position in the camera list the next sweep starts at: the
    /// camera a sweep's budget ran out before, so no camera's backlog
    /// starves the cameras after it.
    next_start: AtomicUsize,
    on_duty: Box<dyn Fn() -> bool + Send + Sync>,
}

impl std::fmt::Debug for RetentionSweeper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetentionSweeper")
            .field("interval", &self.config.sweep_interval)
            .field("min_per_sweep", &self.config.min_per_sweep)
            .field("per_camera_per_sweep", &self.config.per_camera_per_sweep)
            .finish_non_exhaustive()
    }
}

/// `at` minus `by`, saturating at the earliest timestamp.
fn before(at: Timestamp, by: Duration) -> Timestamp {
    SignedDuration::try_from(by)
        .ok()
        .and_then(|d| at.checked_sub(d).ok())
        .unwrap_or(Timestamp::MIN)
}

/// `at` plus `by`, saturating at the latest timestamp.
fn after(at: Timestamp, by: Duration) -> Timestamp {
    SignedDuration::try_from(by)
        .ok()
        .and_then(|d| at.checked_add(d).ok())
        .unwrap_or(Timestamp::MAX)
}

/// The span around a chunk whose events and motion keep it: footage within
/// the post-roll after an event or motion, or within the pre-roll before
/// one.
fn widened(chunk: &Chunk, settings: &RecordingSettings) -> (Timestamp, Timestamp) {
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
fn requeue_promoted(queue: &mut VecDeque<Chunk>, promoted: Chunk, complete: bool) {
    let after = queue
        .iter()
        .position(|c| c.tier == ChunkTier::Event && c.ended_at > promoted.ended_at);
    match after {
        Some(i) => queue.insert(i, promoted),
        None if complete => queue.push_back(promoted),
        None => {}
    }
}

/// Take `n` from the sweep's budget.
fn spend(budget: &mut u32, n: usize) {
    *budget = budget.saturating_sub(u32::try_from(n).unwrap_or(u32::MAX));
}

impl RetentionSweeper {
    #[must_use]
    pub fn new(
        config: RetentionConfig,
        policies: Arc<dyn RecordingPolicies>,
        storage: Arc<dyn Storage>,
        chunks: Arc<dyn ChunkRepo>,
        reviews: Arc<dyn ReviewRepo>,
    ) -> Self {
        Self {
            config,
            policies,
            storage,
            chunks,
            reviews,
            stills: None,
            activity: None,
            plates: None,
            limits: Vec::new(),
            identities: StoreIdentities::default(),
            next_start: AtomicUsize::new(0),
            on_duty: Box::new(|| true),
        }
    }

    /// Name the stores behind the storage: no sweep or eviction deletes
    /// while the primary one is not verified (adr/0061).
    #[must_use]
    pub fn with_identities(mut self, identities: StoreIdentities) -> Self {
        self.identities = identities;
        self
    }

    /// Sweep the cameras' still frames too (adr/0065).
    #[must_use]
    pub fn with_stills(mut self, stills: Arc<dyn StillRepo>) -> Self {
        self.stills = Some(stills);
        self
    }

    /// Sweep the motion-activity rows no footage was stored for too
    /// (adr/0070).
    #[must_use]
    pub fn with_activity(mut self, activity: Arc<dyn ActivityRepo>) -> Self {
        self.activity = Some(activity);
        self
    }

    /// Delete the licence plates whose footage a pass deleted, or that never
    /// had any, too (adr/0080).
    #[must_use]
    pub fn with_plates(mut self, detections: Arc<dyn DetectionRepo>) -> Self {
        self.plates = Some(detections);
        self
    }

    /// Have [`Self::run`] do nothing while `on_duty` says no: of several
    /// servers on one database, only one sweeps (adr/0075).
    #[must_use]
    pub fn while_on_duty(mut self, on_duty: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.on_duty = Box::new(on_duty);
        self
    }

    /// Run the sweeper until `cancel` fires.
    #[instrument(skip_all)]
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), RecordError> {
        info!(
            interval_secs = self.config.sweep_interval.as_secs(),
            eviction = !self.limits.is_empty(),
            "retention sweeper started"
        );
        let mut ticker = tokio::time::interval(self.config.sweep_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pressure_ticker = tokio::time::interval(eviction::CHECK_INTERVAL);
        pressure_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    debug!("retention sweeper cancelled");
                    return Ok(());
                }
                _ = ticker.tick() => {
                    if !(self.on_duty)() {
                        continue;
                    }
                    if let Err(e) = self.sweep_once().await {
                        error!(error = %e, "retention sweep failed");
                    }
                }
                _ = pressure_ticker.tick(), if !self.limits.is_empty() => {
                    if !(self.on_duty)() {
                        continue;
                    }
                    if let Err(e) = self.evict_if_pressured().await {
                        error!(error = %e, "eviction pass failed");
                    }
                }
            }
        }
    }

    /// Run one sweep pass at the current time. Public for tests + manual
    /// `falcon retention sweep`.
    #[instrument(skip(self))]
    pub async fn sweep_once(&self) -> Result<SweepReport, RecordError> {
        self.sweep_at(Timestamp::now()).await
    }

    /// One sweep as of `now`: per camera, tier its pending chunks, delete
    /// the chunks whose tier's window has passed, then enforce its quota.
    /// Every chunk tiered or deleted counts against the shared per-sweep
    /// budget, which grows with the fleet ([`RetentionConfig::budget`]), so
    /// one pass's storage and database load stays proportional to what the
    /// cameras write; the remainder goes next sweep, which starts at the
    /// first camera this one did not reach.
    pub(crate) async fn sweep_at(&self, now: Timestamp) -> Result<SweepReport, RecordError> {
        self.identities.verify_for_deletes().await?;
        let mut report = SweepReport::default();
        let cameras = self.policies.current().await?;
        let mut budget = self.config.budget(cameras.len());
        let start = self
            .next_start
            .load(Ordering::Relaxed)
            .checked_rem(cameras.len())
            .unwrap_or(0);
        let order = cameras
            .iter()
            .enumerate()
            .cycle()
            .skip(start)
            .take(cameras.len());
        for (at, (camera_id, settings)) in order {
            if budget == 0 {
                self.next_start.store(at, Ordering::Relaxed);
                break;
            }
            self.sweep_camera(*camera_id, settings, now, &mut budget, &mut report)
                .await?;
        }
        if let Some(stills) = &self.stills {
            report.stills = self.sweep_stills(stills.as_ref(), &cameras, now).await?;
        }
        if let Some(activity) = &self.activity {
            // Footage reaches the database after the frames analysis saw, so
            // no row is judged before a chunk would be.
            let settled = before(now, self.config.decision_delay);
            report.activity = activity.settle(settled).await?;
            counter!("falcon_retention_activity_deleted_total").increment(report.activity);
        }
        report.plates = self.sweep_plates(now).await?;
        if report.deleted > 0 || report.tiered > 0 || report.stills > 0 || report.plates > 0 {
            info!(
                tiered = report.tiered,
                deleted = report.deleted,
                promoted = report.promoted,
                stills = report.stills,
                activity = report.activity,
                plates = report.plates,
                "retention sweep complete"
            );
        } else {
            debug!("retention sweep complete (nothing to do)");
        }
        Ok(report)
    }

    /// Delete the licence plates without footage as of `now` (adr/0080). One
    /// younger than the decision delay waits: the segment it names may still
    /// be on its way to the database.
    async fn sweep_plates(&self, now: Timestamp) -> Result<u64, RecordError> {
        let Some(plates) = &self.plates else {
            return Ok(0);
        };
        let settled = before(now, self.config.decision_delay);
        let deleted = plates.delete_plates_without_footage(settled).await?;
        counter!("falcon_retention_plates_deleted_total").increment(deleted);
        Ok(deleted)
    }

    async fn sweep_camera(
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
            if tier == ChunkTier::Discard && self.delete_logged(&chunk).await == Deletion::Deleted {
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
            for chunk in expired {
                // An event reported since the chunk was tiered keeps it as
                // event footage instead (adr/0044).
                if tier != ChunkTier::Event && self.overlaps_event(&chunk, settings).await? {
                    self.chunks
                        .set_tier(&chunk.storage_key, ChunkTier::Event)
                        .await?;
                    report.promoted += 1;
                    continue;
                }
                if self.delete_logged(&chunk).await == Deletion::Deleted {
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

    /// Delete the camera's quota candidates until its tiered bytes fit
    /// `quota`, or the budget runs out. A chunk awaiting its tier is
    /// neither counted nor deleted: the review items that decide it may not
    /// be reported yet, so it waits for tiering like any other. A held
    /// chunk is counted but not deleted (adr/0064). A non-event
    /// chunk a review item reported since its tiering overlaps is promoted
    /// to `event` instead, as at expiry (adr/0044), and re-ranked with the
    /// other events by age within the batch already listed
    /// ([`requeue_promoted`]), so promotions cost no extra listing.
    ///
    /// The budget is spent per chunk listed, as at expiry: a promoted chunk
    /// may be visited twice in its batch, so a sweep visits at most twice
    /// its budget and reads at most its budget in rows.
    async fn enforce_quota(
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
                match self.delete_logged(&chunk).await {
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

    /// The tier a sealed chunk earns from its settings, the review items
    /// around it and its neighbours' motion.
    async fn decide(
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

    async fn overlaps_event(
        &self,
        chunk: &Chunk,
        settings: &RecordingSettings,
    ) -> Result<bool, RecordError> {
        let (from, to) = widened(chunk, settings);
        Ok(self.reviews.overlaps(chunk.camera_id, from, to).await?)
    }

    /// [`Self::delete_one`], logging a failure the next sweep retries.
    async fn delete_logged(&self, chunk: &Chunk) -> Deletion {
        match self.delete_one(chunk).await {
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
    /// it, so the hold is looked for again now (adr/0064).
    async fn delete_one(&self, chunk: &Chunk) -> Result<bool, RecordError> {
        let key = StorageKey::new(chunk.storage_key.clone())?;
        if self.chunks.is_held(&chunk.storage_key).await? {
            debug!(storage_key = %chunk.storage_key, "chunk is held; not deleting it");
            return Ok(false);
        }
        self.storage.delete(&key).await?;
        self.chunks.delete(&chunk.storage_key).await?;
        Ok(true)
    }
}
