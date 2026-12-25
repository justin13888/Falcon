//! Eviction (adr/0066): when a store no longer has room for the footage the
//! cameras are about to write, the oldest footage makes way, whatever its
//! camera's recording settings, so that recording goes on. Non-event footage
//! goes before event footage, and a chunk a retention hold pins never does.

mod limit;
mod rate;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use falcon_core::{CameraId, Event, EventBus, EventPayload, RecordingSettings};
use falcon_db::{Chunk, ChunkTier};
use falcon_storage::DiskPressure;
use jiff::Timestamp;
use metrics::gauge;
use tracing::{error, info, instrument, warn};

use super::{Deletion, RetentionSweeper, before};
use crate::error::RecordError;

use limit::Space;
pub(super) use limit::StoreLimit;
use rate::{Evicted, WriteRate};

/// How often free space is checked when eviction is installed — matches the
/// disk monitor's sampling cadence.
pub(super) const CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// The least chunks fetched per batch. Space is measured again between
/// batches, so eviction stops soon after the target is reached.
pub(super) const EVICTION_BATCH: u32 = 2;
/// The least chunks a pass may delete ([`WriteRate::pass_cap`]).
const EVICTION_PASS_CAP: u32 = 16;
/// Batches a pass at its cap is split into.
const BATCHES_PER_PASS: u32 = 8;
/// Chunks a pass may look at for each one it may delete. The rest are those
/// it finds to be event footage or held; the next tick goes on from there.
const VISITS_PER_DELETION: u32 = 8;
/// Chunks that may fail to delete before a pass gives up until the next
/// tick: past this many it is the store that fails, not the chunks.
const EVICTION_MAX_FAILURES: usize = 16;

/// Tunables for eviction ([stream/retention](../../docs/stream/retention.md)
/// eviction).
#[derive(Debug, Clone)]
pub struct EvictionConfig {
    /// How long the cameras must be able to go on writing at the rate they
    /// write now; with less room than that, eviction starts
    /// (`storage.evict_horizon`).
    pub horizon: Duration,
    /// Free bytes below which eviction starts however little is being
    /// written (`storage.disk_min_free_bytes`). A store quota ignores it.
    pub watermark_bytes: u64,
    /// How far past the point it starts at eviction goes on
    /// (`storage.disk_evict_hysteresis_bytes`).
    pub hysteresis_bytes: u64,
}

impl RetentionSweeper {
    /// Keep the disk `pressure` reads, the one footage is stored on, able to take `config.horizon` of
    /// recording by evicting footage, regardless of every camera's recording
    /// settings ([stream/retention] eviction, D5).
    #[must_use]
    pub fn with_disk_eviction(
        mut self,
        pressure: Arc<dyn DiskPressure>,
        config: EvictionConfig,
        bus: Arc<dyn EventBus>,
    ) -> Self {
        self.limits
            .push(StoreLimit::new(Space::Disk(pressure), config, bus));
        self
    }

    /// Keep all cameras' footage `config.horizon` of recording short of
    /// `quota_bytes`, likewise: for a store that reports no free space
    /// (`storage.store_quota_bytes`).
    #[must_use]
    pub fn with_store_quota(
        mut self,
        quota_bytes: u64,
        config: EvictionConfig,
        bus: Arc<dyn EventBus>,
    ) -> Self {
        self.limits
            .push(StoreLimit::new(Space::Quota(quota_bytes), config, bus));
        self
    }

    /// Check each limit once and evict footage for one that is short.
    /// Public for tests.
    #[instrument(skip(self))]
    pub async fn evict_if_pressured(&self) -> Result<usize, RecordError> {
        self.evict_at(Timestamp::now()).await
    }

    /// [`Self::evict_if_pressured`] as of `now`.
    pub(crate) async fn evict_at(&self, now: Timestamp) -> Result<usize, RecordError> {
        if self.limits.is_empty() {
            return Ok(0);
        }
        // Retention deletes nothing younger than the decision delay, so
        // footage that young shows all that was written.
        let window = self.config.decision_delay;
        let writes = self.chunks.writes_between(before(now, window), now).await?;
        let rate = WriteRate::measured(&writes, window);
        let mut evicted = 0;
        for limit in &self.limits {
            let mut gone = Evicted::default();
            let relieved = self.relieve(limit, rate, &mut gone).await;
            // What a pass that failed half-way deleted is gone all the same.
            for (_, camera) in gone.cameras {
                limit
                    .bus
                    .publish(Event::new(EventPayload::FootageEvicted(camera)));
            }
            // Told last: a recovery ends the spell the footage was taken in.
            if let Some(detail) = relieved? {
                limit.recovered(detail);
            }
            evicted += gone.chunks as usize;
        }
        if evicted > 0 {
            self.sweep_plates(now).await?;
        }
        Ok(evicted)
    }

    /// Evict until `limit` has its target free, the pass reaches its cap, or
    /// nothing is left to take. Unknown free space (no successful sample)
    /// never evicts. Returns what to say of the limit's recovery, if it has.
    async fn relieve(
        &self,
        limit: &StoreLimit,
        rate: WriteRate,
        gone: &mut Evicted,
    ) -> Result<Option<String>, RecordError> {
        let stored = match limit.space {
            Space::Quota(_) => self.chunks.sealed_bytes().await?,
            Space::Disk(_) => 0,
        };
        // Bytes free once `gone` has gone.
        let free_after = |gone: &Evicted| match &limit.space {
            Space::Disk(pressure) => pressure.free_bytes(),
            Space::Quota(quota) => Some(quota.saturating_sub(stored.saturating_sub(gone.bytes))),
        };
        let Some(free) = free_after(gone) else {
            return Ok(None);
        };
        let room = match limit.space {
            Space::Quota(quota) => quota.saturating_sub(self.chunks.held_bytes().await?),
            // Summing the footage reads its whole index, and changes
            // nothing while half of what is free covers the horizon.
            Space::Disk(_) if free / 2 >= rate.bytes_over(limit.config.horizon) => free,
            Space::Disk(_) => {
                let footage = self.chunks.sealed_bytes().await?;
                let held = self.chunks.held_bytes().await?;
                free.saturating_add(footage.saturating_sub(held))
            }
        };
        let (start, target) = limit.thresholds(rate, room);
        let kind = limit.kind().as_str();
        #[allow(clippy::cast_precision_loss)]
        gauge!("falcon_storage_evict_below_bytes", "limit" => kind).set(start as f64);
        if let Space::Disk(pressure) = &limit.space {
            pressure.evicts_below(start);
        }
        if free >= start {
            let recovering = limit.active.load(Ordering::Relaxed);
            return Ok(recovering.then(|| format!("{free} bytes free, enough again")));
        }
        self.identities.verify_for_deletes().await?;

        limit.set_active(true);
        limit.health.degrade(format!(
            "eviction active ({kind}): {free} bytes free, below the {start} \
             kept for new footage (storage.evict_horizon at the current \
             write rate, storage.disk_min_free_bytes for a disk); deleting \
             the oldest footage regardless of recording settings"
        ));
        warn!(
            limit = kind,
            free_bytes = free,
            evict_below = start,
            write_bytes_per_second = rate.bytes,
            "store short of room for new footage; evicting the oldest"
        );
        self.evict(limit, rate, (free, target), &free_after, gone)
            .await
    }

    /// Delete eviction candidates in order until `free` bytes, measured
    /// again by `free_after` between batches, reach `target`. Returns what
    /// to say of the recovery when they do.
    async fn evict(
        &self,
        limit: &StoreLimit,
        rate: WriteRate,
        (mut free, target): (u64, u64),
        free_after: &(impl Fn(&Evicted) -> Option<u64> + Sync),
        gone: &mut Evicted,
    ) -> Result<Option<String>, RecordError> {
        let kind = limit.kind();
        let settings: HashMap<CameraId, RecordingSettings> =
            self.policies.current().await?.into_iter().collect();
        let cap = rate.pass_cap();
        let batch_size = EVICTION_BATCH.max(cap / BATCHES_PER_PASS);
        let mut visits = cap.saturating_mul(VISITS_PER_DELETION);
        // Listed first again, so each listing asks for as many more.
        let mut failed = HashSet::new();
        while gone.chunks < cap && visits > 0 && failed.len() < EVICTION_MAX_FAILURES {
            let skipped = u32::try_from(failed.len()).unwrap_or(0);
            let mut batch = self
                .chunks
                .list_eviction_candidates(batch_size.saturating_add(skipped))
                .await?;
            batch.retain(|chunk| !failed.contains(&chunk.storage_key));
            if batch.is_empty() {
                error!(
                    limit = kind.as_str(),
                    "store short of room but no evictable chunks remain \
                     (only open chunks, footage under a retention hold, \
                     chunks that fail to delete or non-footage data left)"
                );
                return Ok(None);
            }
            let mut promoted = false;
            let so_far = gone.bytes;
            for chunk in batch {
                let enough = free.saturating_add(gone.bytes - so_far) >= target;
                // A promoted chunk may be older than the events listed.
                let out_of_order = promoted && chunk.tier == ChunkTier::Event;
                if enough
                    || out_of_order
                    || gone.chunks >= cap
                    || failed.len() >= EVICTION_MAX_FAILURES
                {
                    break;
                }
                visits = visits.saturating_sub(1);
                if chunk.tier != ChunkTier::Event
                    && self.is_event_footage(&chunk, &settings).await?
                {
                    self.chunks
                        .set_tier(&chunk.storage_key, ChunkTier::Event)
                        .await?;
                    promoted = true;
                    continue;
                }
                match self.delete_logged(&chunk).await {
                    Deletion::Deleted => gone.add(kind, &chunk),
                    // Held since it was listed, and not listed again.
                    Deletion::Held => {}
                    Deletion::Failed => {
                        failed.insert(chunk.storage_key);
                    }
                }
            }
            if let Space::Disk(pressure) = &limit.space {
                pressure.resample();
            }
            // Lost the ability to measure: stop deleting immediately.
            let Some(now_free) = free_after(gone) else {
                break;
            };
            free = now_free;
            if free >= target {
                info!(
                    limit = kind.as_str(),
                    evicted = gone.chunks,
                    free_bytes = free,
                    "eviction target reached"
                );
                return Ok(Some(format!(
                    "eviction brought free space to {free} bytes (target \
                     {target}); {} chunks evicted",
                    gone.chunks
                )));
            }
        }
        warn!(
            limit = kind.as_str(),
            evicted = gone.chunks,
            cap,
            "eviction pass ended while still short of room; continuing next tick"
        );
        Ok(None)
    }

    /// Whether a review item overlaps the chunk, by its camera's pre- and
    /// post-roll, or the defaults for a camera whose settings cannot be
    /// read.
    async fn is_event_footage(
        &self,
        chunk: &Chunk,
        settings: &HashMap<CameraId, RecordingSettings>,
    ) -> Result<bool, RecordError> {
        match settings.get(&chunk.camera_id) {
            Some(settings) => self.overlaps_event(chunk, settings).await,
            None => {
                self.overlaps_event(chunk, &RecordingSettings::default())
                    .await
            }
        }
    }
}
