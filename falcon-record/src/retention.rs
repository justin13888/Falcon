//! Retention sweeper (adr/0064): tiers each camera's sealed chunks by its
//! recording settings, deletes whole chunks whose tier's day window has
//! passed, and enforces each camera's byte quota; plus the emergency
//! disk-pressure eviction loop (oldest-first, ignoring every setting) that
//! keeps recording alive when the disk runs out. Only sealed chunks are
//! ever deleted: an open chunk is still being written. A chunk a retention
//! hold pins is never deleted, by any of these.

mod policies;
#[cfg(test)]
mod tests;

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use falcon_core::{CameraId, HealthSignal, RecordingMode, RecordingSettings};
use falcon_db::{Chunk, ChunkRepo, ChunkTier, ReviewRepo};
use falcon_storage::{DiskPressure, Storage, StorageKey, StoreIdentities};
use jiff::{SignedDuration, Timestamp};
use metrics::{counter, gauge};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

pub use self::policies::{CameraRecordingPolicies, RecordingPolicies, StaticPolicies};
use crate::error::RecordError;
use crate::schedule::{ChunkFacts, keep_for, mode_over, tier_for};

/// How often disk pressure is checked when eviction is installed — matches
/// the disk monitor's sampling cadence.
const EVICTION_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// Chunks fetched per eviction batch (pressure is re-sampled between
/// batches so eviction stops as soon as the target is reached). A chunk is
/// about a minute of one camera, so a batch is two minutes of footage.
const EVICTION_BATCH: u32 = 2;
/// Hard per-pass eviction cap — bounds one pass's storage/DB load even
/// under extreme pressure; the next tick continues. Sixteen chunks a minute
/// outpaces the footage eight cameras write.
const EVICTION_PASS_CAP: usize = 16;
/// Chunks that may fail to delete before a pass gives up until the next
/// tick: past this many it is the store that fails, not the chunks.
const EVICTION_MAX_FAILURES: usize = 16;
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

/// Tunables for emergency disk-pressure eviction
/// ([stream/retention](../../docs/stream/retention.md) eviction).
#[derive(Debug, Clone)]
pub struct EvictionConfig {
    /// Eviction starts below this free-bytes watermark
    /// (`storage.disk_min_free_bytes` — the same line that degrades
    /// readiness).
    pub watermark_bytes: u64,
    /// Eviction stops (and the health component recovers) at
    /// `watermark + hysteresis` (`storage.disk_evict_hysteresis_bytes`).
    pub hysteresis_bytes: u64,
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

struct EvictionState {
    pressure: Arc<dyn DiskPressure>,
    config: EvictionConfig,
    /// Edge-triggered `storage:disk` component (core/event-bus.md).
    health: HealthSignal,
    /// Mirrors the `falcon_storage_eviction_active` gauge.
    active: AtomicBool,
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
}

pub struct RetentionSweeper {
    config: RetentionConfig,
    policies: Arc<dyn RecordingPolicies>,
    storage: Arc<dyn Storage>,
    chunks: Arc<dyn ChunkRepo>,
    reviews: Arc<dyn ReviewRepo>,
    eviction: Option<EvictionState>,
    /// The stores behind `storage`, checked before each deleting pass.
    identities: StoreIdentities,
    /// The position in the camera list the next sweep starts at: the
    /// camera a sweep's budget ran out before, so no camera's backlog
    /// starves the cameras after it.
    next_start: AtomicUsize,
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
            eviction: None,
            identities: StoreIdentities::default(),
            next_start: AtomicUsize::new(0),
        }
    }

    /// Name the stores behind the storage: no sweep or eviction deletes
    /// while the primary one is not verified (adr/0061).
    #[must_use]
    pub fn with_identities(mut self, identities: StoreIdentities) -> Self {
        self.identities = identities;
        self
    }

    /// Install emergency disk-pressure eviction: when `pressure` reports
    /// free bytes below the watermark, the sweeper evicts the oldest sealed
    /// chunks — regardless of every camera's recording settings — until
    /// free space clears `watermark + hysteresis` ([stream/retention]
    /// eviction, D5).
    #[must_use]
    pub fn with_eviction(
        mut self,
        pressure: Arc<dyn DiskPressure>,
        config: EvictionConfig,
        health: HealthSignal,
    ) -> Self {
        self.eviction = Some(EvictionState {
            pressure,
            config,
            health,
            active: AtomicBool::new(false),
        });
        self
    }

    /// Run the sweeper until `cancel` fires.
    #[instrument(skip_all)]
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), RecordError> {
        info!(
            interval_secs = self.config.sweep_interval.as_secs(),
            eviction = self.eviction.is_some(),
            "retention sweeper started"
        );
        let mut ticker = tokio::time::interval(self.config.sweep_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pressure_ticker = tokio::time::interval(EVICTION_CHECK_INTERVAL);
        pressure_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    debug!("retention sweeper cancelled");
                    return Ok(());
                }
                _ = ticker.tick() => {
                    if let Err(e) = self.sweep_once().await {
                        error!(error = %e, "retention sweep failed");
                    }
                }
                _ = pressure_ticker.tick(), if self.eviction.is_some() => {
                    if let Err(e) = self.evict_if_pressured().await {
                        error!(error = %e, "disk-pressure eviction pass failed");
                    }
                }
            }
        }
    }

    /// One disk-pressure check + (when below the watermark) eviction pass.
    /// Public for tests.
    ///
    /// Oldest sealed chunks go first, whatever their recording's status or
    /// tier: a sealed chunk is finished footage, and a continuous recording
    /// that runs for weeks must be evictable too. Every camera's recording
    /// settings are deliberately ignored (D5); open chunks and held ones
    /// (adr/0064) are never touched. Pressure is re-sampled between small batches so eviction
    /// stops as soon as free space clears `watermark + hysteresis`. Unknown
    /// pressure (no successful sample) never evicts.
    #[instrument(skip(self))]
    pub async fn evict_if_pressured(&self) -> Result<usize, RecordError> {
        let Some(ev) = &self.eviction else {
            return Ok(0);
        };
        let Some(free) = ev.pressure.min_free_bytes() else {
            return Ok(0);
        };
        if free >= ev.config.watermark_bytes {
            if ev.active.swap(false, Ordering::Relaxed) {
                gauge!("falcon_storage_eviction_active").set(0.0);
                ev.health.recover(format!(
                    "free space recovered above the watermark ({free} bytes free)"
                ));
            }
            return Ok(0);
        }
        self.identities.verify_for_deletes().await?;

        if !ev.active.swap(true, Ordering::Relaxed) {
            gauge!("falcon_storage_eviction_active").set(1.0);
        }
        ev.health.degrade(format!(
            "emergency eviction active: {free} bytes free, below the \
             {} watermark (storage.disk_min_free_bytes); evicting oldest \
             footage regardless of recording settings \
             (storage.disk_evict_enabled)",
            ev.config.watermark_bytes
        ));
        warn!(
            free_bytes = free,
            watermark = ev.config.watermark_bytes,
            "disk below watermark; evicting oldest sealed chunks"
        );

        let target = ev
            .config
            .watermark_bytes
            .saturating_add(ev.config.hysteresis_bytes);
        let mut evicted = 0usize;
        // Listed first again, so each listing asks for as many more.
        let mut failed = HashSet::new();
        while evicted < EVICTION_PASS_CAP && failed.len() < EVICTION_MAX_FAILURES {
            let limit = EVICTION_BATCH.saturating_add(u32::try_from(failed.len()).unwrap_or(0));
            let mut batch = self.chunks.list_eviction_candidates(limit).await?;
            batch.retain(|chunk| !failed.contains(&chunk.storage_key));
            if batch.is_empty() {
                error!(
                    "disk below watermark but no evictable chunks remain \
                     (only open chunks, footage under a retention hold or \
                     non-footage data left)"
                );
                break;
            }
            for chunk in batch {
                if evicted >= EVICTION_PASS_CAP {
                    break;
                }
                match self.delete_one(&chunk).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        warn!(error = %e, storage_key = %chunk.storage_key,
                            "failed to evict chunk; will retry");
                        failed.insert(chunk.storage_key);
                        continue;
                    }
                }
                counter!("falcon_storage_evicted_chunks_total",
                    "camera" => chunk.camera_id.to_string())
                .increment(1);
                evicted += 1;
            }
            ev.pressure.resample();
            match ev.pressure.min_free_bytes() {
                Some(free) if free >= target => {
                    ev.active.store(false, Ordering::Relaxed);
                    gauge!("falcon_storage_eviction_active").set(0.0);
                    ev.health.recover(format!(
                        "eviction freed space to {free} bytes \
                         (target {target}); {evicted} chunks evicted"
                    ));
                    info!(evicted, free_bytes = free, "eviction target reached");
                    return Ok(evicted);
                }
                Some(_) => {}
                // Lost the ability to measure: stop deleting immediately.
                None => break,
            }
        }
        warn!(
            evicted,
            cap = EVICTION_PASS_CAP,
            "eviction pass ended while still below target; continuing next tick"
        );
        Ok(evicted)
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
        if report.deleted > 0 || report.tiered > 0 {
            info!(
                tiered = report.tiered,
                deleted = report.deleted,
                promoted = report.promoted,
                "retention sweep complete"
            );
        } else {
            debug!("retention sweep complete (nothing to do)");
        }
        Ok(report)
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
