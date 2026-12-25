//! Retention sweeper (adr/0066): tiers each camera's sealed chunks by its
//! recording settings, deletes whole chunks whose tier's day window has
//! passed, and enforces each camera's byte quota; plus the eviction loop
//! (`eviction`) that keeps recording alive when the store fills up. Only
//! sealed chunks are ever deleted: an open chunk is still being written. A
//! chunk a retention hold pins is never deleted, by any of these. The
//! motion-activity rows go with the chunks they describe (adr/0070), and
//! licence plates with the segments they were read from (adr/0080).

mod config;
mod delete;
mod eviction;
mod policies;
mod quota;
mod stills;
mod sweep;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use falcon_db::{ActivityRepo, ChunkRepo, DetectionRepo, ReviewRepo, StillRepo};
use falcon_storage::{Storage, StoreIdentities};
use jiff::Timestamp;
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument};

pub use self::eviction::EvictionConfig;
use self::eviction::StoreLimit;
pub use self::policies::{CameraRecordingPolicies, RecordingPolicies, StaticPolicies};
use crate::error::RecordError;

pub use config::RetentionConfig;
use delete::Deletion;
use sweep::before;

/// The shortest time a sealed chunk waits before it is tiered, so the
/// review items around it, and its neighbours' motion marks, have been
/// reported (adr/0044).
const MIN_DECISION_DELAY: Duration = Duration::from_secs(600);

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
}
