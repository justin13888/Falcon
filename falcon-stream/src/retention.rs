//! Retention sweeper: deletes segments older than the per-camera window,
//! plus the emergency disk-pressure eviction loop (oldest-first, ignoring
//! `retention_days`) that keeps recording alive when the disk runs out.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use falcon_core::{CameraId, HealthSignal};
use falcon_db::{Segment, SegmentRepo};
use falcon_storage::{DiskPressure, Storage, StorageKey};
use jiff::{SignedDuration, Timestamp};
use metrics::{counter, gauge};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::error::StreamError;

/// How often disk pressure is checked when eviction is installed — matches
/// the disk monitor's sampling cadence.
const EVICTION_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// Segments fetched per eviction batch (pressure is re-sampled between
/// batches so eviction stops as soon as the target is reached).
const EVICTION_BATCH: u32 = 50;
/// Hard per-pass eviction cap — bounds one pass's storage/DB load even
/// under extreme pressure; the next tick continues.
const EVICTION_PASS_CAP: usize = 500;

/// One camera's retention window.
#[derive(Debug, Clone, Copy)]
pub struct CameraRetention {
    pub camera_id: CameraId,
    /// Days to keep this camera's segments. `0` keeps them forever (the camera
    /// is skipped every sweep).
    pub retention_days: u32,
}

/// Tunables for the sweeper.
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    /// Per-camera retention windows. Retention is disabled only when *every*
    /// camera opts out (`retention_days = 0`, or no cameras configured).
    pub cameras: Vec<CameraRetention>,
    /// How often to run a sweep.
    pub sweep_interval: Duration,
    /// Maximum segments deleted per sweep pass, shared across all cameras.
    pub max_per_sweep: u32,
}

impl RetentionConfig {
    /// Build a config from the configured cameras. `max_per_sweep` defaults to
    /// 200.
    #[must_use]
    pub fn new(cameras: Vec<CameraRetention>, sweep_interval: Duration) -> Self {
        Self {
            cameras,
            sweep_interval,
            max_per_sweep: 200,
        }
    }

    /// Retention runs only if at least one camera keeps its segments for a
    /// bounded window.
    #[must_use]
    fn enabled(&self) -> bool {
        self.cameras.iter().any(|c| c.retention_days > 0)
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

struct EvictionState {
    pressure: Arc<dyn DiskPressure>,
    config: EvictionConfig,
    /// Edge-triggered `storage:disk` component (core/event-bus.md).
    health: HealthSignal,
    /// Mirrors the `falcon_storage_eviction_active` gauge.
    active: AtomicBool,
}

pub struct RetentionSweeper {
    config: RetentionConfig,
    storage: Arc<dyn Storage>,
    segments: Arc<dyn SegmentRepo>,
    eviction: Option<EvictionState>,
}

impl std::fmt::Debug for RetentionSweeper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetentionSweeper")
            .field("cameras", &self.config.cameras.len())
            .field("interval", &self.config.sweep_interval)
            .finish()
    }
}

impl RetentionSweeper {
    #[must_use]
    pub fn new(
        config: RetentionConfig,
        storage: Arc<dyn Storage>,
        segments: Arc<dyn SegmentRepo>,
    ) -> Self {
        Self {
            config,
            storage,
            segments,
            eviction: None,
        }
    }

    /// Install emergency disk-pressure eviction: when `pressure` reports
    /// free bytes below the watermark, the sweeper evicts the oldest ended
    /// segments — regardless of `retention_days` — until free space clears
    /// `watermark + hysteresis` ([stream/retention] eviction, D5).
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
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), StreamError> {
        let retention_enabled = self.config.enabled();
        if !retention_enabled && self.eviction.is_none() {
            info!("retention disabled (every camera keeps segments forever)");
            cancel.cancelled().await;
            return Ok(());
        }
        info!(
            cameras = self.config.cameras.len(),
            interval_secs = self.config.sweep_interval.as_secs(),
            retention_enabled,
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
                _ = ticker.tick(), if retention_enabled => {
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
    /// Oldest ended segments go first, `retention_days` is deliberately
    /// ignored (D5), and active recordings are excluded by the repo query.
    /// Pressure is re-sampled between small batches so eviction stops as
    /// soon as free space clears `watermark + hysteresis`. Unknown pressure
    /// (no successful sample) never evicts.
    #[instrument(skip(self))]
    pub async fn evict_if_pressured(&self) -> Result<usize, StreamError> {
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

        if !ev.active.swap(true, Ordering::Relaxed) {
            gauge!("falcon_storage_eviction_active").set(1.0);
        }
        ev.health.degrade(format!(
            "emergency eviction active: {free} bytes free, below the \
             {} watermark (storage.disk_min_free_bytes); evicting oldest \
             footage regardless of retention_days \
             (storage.disk_evict_enabled)",
            ev.config.watermark_bytes
        ));
        warn!(
            free_bytes = free,
            watermark = ev.config.watermark_bytes,
            "disk below watermark; evicting oldest ended segments"
        );

        let target = ev
            .config
            .watermark_bytes
            .saturating_add(ev.config.hysteresis_bytes);
        let mut evicted = 0usize;
        while evicted < EVICTION_PASS_CAP {
            let batch = self.segments.list_oldest_ended(EVICTION_BATCH).await?;
            if batch.is_empty() {
                error!(
                    "disk below watermark but no evictable segments remain \
                     (only active recordings or non-segment data left)"
                );
                break;
            }
            for seg in batch {
                if evicted >= EVICTION_PASS_CAP {
                    break;
                }
                if let Err(e) = self.delete_one(&seg).await {
                    warn!(error = %e, storage_key = %seg.storage_key,
                        "failed to evict segment; will retry");
                    continue;
                }
                counter!("falcon_storage_evicted_segments_total",
                    "camera" => seg.camera_id.to_string())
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
                         (target {target}); {evicted} segments evicted"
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

    /// Run one sweep pass. Public for tests + manual `falcon retention sweep`.
    #[instrument(skip(self))]
    pub async fn sweep_once(&self) -> Result<usize, StreamError> {
        let mut budget = self.config.max_per_sweep;
        let mut deleted = 0usize;
        for cam in &self.config.cameras {
            if budget == 0 {
                break;
            }
            // `retention_days = 0` means keep forever: skip this camera.
            if cam.retention_days == 0 {
                continue;
            }
            let cutoff =
                Timestamp::now() - SignedDuration::from_hours(24 * i64::from(cam.retention_days));
            let expired = self
                .segments
                .list_expired_for_camera(cam.camera_id, cutoff, budget)
                .await?;
            // The per-sweep cap is a shared budget: every row fetched counts
            // against it so a single pass's storage/DB load stays bounded
            // across the whole fleet.
            budget = budget.saturating_sub(u32::try_from(expired.len()).unwrap_or(u32::MAX));
            for seg in expired {
                if let Err(e) = self.delete_one(&seg).await {
                    warn!(
                        error = %e,
                        camera_id = %cam.camera_id,
                        storage_key = %seg.storage_key,
                        "failed to delete expired segment; will retry next sweep"
                    );
                    continue;
                }
                counter!("falcon_retention_deleted_total").increment(1);
                deleted += 1;
            }
        }
        if deleted > 0 {
            info!(deleted, "retention sweep complete");
        } else {
            debug!("retention sweep complete (no deletions)");
        }
        Ok(deleted)
    }

    async fn delete_one(&self, seg: &Segment) -> Result<(), StreamError> {
        let key = StorageKey::new(seg.storage_key.clone())?;
        self.storage.delete(&key).await?;
        self.segments.delete(seg.id).await?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use bytes::Bytes;
    use falcon_core::{CameraId, RecordingId, SegmentId};
    use falcon_db::{
        Pool, RecordingRepo, Segment, SqlxCameraRepo, SqlxRecordingRepo, SqlxSegmentRepo,
    };
    use falcon_storage::{ContentType, OpendalStorage};

    use super::*;
    use crate::test_helpers::insert_camera;

    async fn seed_segment(
        segments: &dyn SegmentRepo,
        storage: &dyn Storage,
        camera_id: CameraId,
        recording_id: RecordingId,
        seq: u64,
        age_days: i64,
    ) -> Segment {
        let key = format!("c/{camera_id}/seg-{seq:08}.m4s");
        let storage_key = StorageKey::new(key.clone()).unwrap();
        storage
            .put(
                &storage_key,
                Bytes::from_static(b"x"),
                ContentType::octet_stream(),
            )
            .await
            .unwrap();
        let seg = Segment {
            id: SegmentId::new(),
            recording_id,
            camera_id,
            sequence: seq,
            started_at: Timestamp::now() - SignedDuration::from_hours(24 * age_days),
            duration_seconds: 2.0,
            size_bytes: 1,
            storage_key: key,
            content_type: "video/iso.segment".into(),
            is_keyframe_aligned: true,
        };
        segments.insert(&seg).await.unwrap();
        seg
    }

    #[tokio::test]
    async fn sweep_deletes_expired_only() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cam_repo = SqlxCameraRepo::new(pool.clone());
        let cam_id = CameraId::new();
        insert_camera(&cam_repo, cam_id).await;
        let rec_repo = SqlxRecordingRepo::new(pool.clone());
        let rid = rec_repo
            .start(
                cam_id,
                Timestamp::now() - SignedDuration::from_hours(24 * 40),
            )
            .await
            .unwrap()
            .id;

        let segs: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let old = seed_segment(segs.as_ref(), storage.as_ref(), cam_id, rid, 0, 40).await;
        let fresh = seed_segment(segs.as_ref(), storage.as_ref(), cam_id, rid, 1, 1).await;

        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: vec![CameraRetention {
                    camera_id: cam_id,
                    retention_days: 7,
                }],
                sweep_interval: Duration::from_secs(60),
                max_per_sweep: 10,
            },
            storage.clone(),
            segs.clone(),
        );
        let deleted = sweeper.sweep_once().await.unwrap();
        assert_eq!(deleted, 1);
        // Old gone from both storage and DB.
        let old_key = StorageKey::new(old.storage_key.clone()).unwrap();
        assert!(storage.head(&old_key).await.unwrap().is_none());
        assert!(segs.get(old.id).await.unwrap().is_none());
        // Fresh remains.
        let fresh_key = StorageKey::new(fresh.storage_key.clone()).unwrap();
        assert!(storage.head(&fresh_key).await.unwrap().is_some());
        assert!(segs.get(fresh.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn per_camera_retention_honors_each_window() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cam_repo = SqlxCameraRepo::new(pool.clone());
        let rec_repo = SqlxRecordingRepo::new(pool.clone());
        let segs: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());

        // Three cameras: 1-day, 30-day, and keep-forever (0) retention. Each
        // owns one segment aged 5 days.
        let short_cam = CameraId::new();
        let long_cam = CameraId::new();
        let forever_cam = CameraId::new();
        for cam in [short_cam, long_cam, forever_cam] {
            insert_camera(&cam_repo, cam).await;
        }
        let short_rid = rec_repo
            .start(
                short_cam,
                Timestamp::now() - SignedDuration::from_hours(24 * 6),
            )
            .await
            .unwrap()
            .id;
        let long_rid = rec_repo
            .start(
                long_cam,
                Timestamp::now() - SignedDuration::from_hours(24 * 6),
            )
            .await
            .unwrap()
            .id;
        let forever_rid = rec_repo
            .start(
                forever_cam,
                Timestamp::now() - SignedDuration::from_hours(24 * 6),
            )
            .await
            .unwrap()
            .id;

        let short_seg =
            seed_segment(segs.as_ref(), storage.as_ref(), short_cam, short_rid, 0, 5).await;
        let long_seg =
            seed_segment(segs.as_ref(), storage.as_ref(), long_cam, long_rid, 0, 5).await;
        let forever_seg = seed_segment(
            segs.as_ref(),
            storage.as_ref(),
            forever_cam,
            forever_rid,
            0,
            5,
        )
        .await;

        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: vec![
                    CameraRetention {
                        camera_id: short_cam,
                        retention_days: 1,
                    },
                    CameraRetention {
                        camera_id: long_cam,
                        retention_days: 30,
                    },
                    CameraRetention {
                        camera_id: forever_cam,
                        retention_days: 0,
                    },
                ],
                sweep_interval: Duration::from_secs(60),
                max_per_sweep: 100,
            },
            storage.clone(),
            segs.clone(),
        );

        let deleted = sweeper.sweep_once().await.unwrap();
        // Only the 1-day camera's 5-day-old segment expires.
        assert_eq!(deleted, 1);

        // Short (1-day) camera: gone from storage and DB.
        let short_key = StorageKey::new(short_seg.storage_key.clone()).unwrap();
        assert!(storage.head(&short_key).await.unwrap().is_none());
        assert!(segs.get(short_seg.id).await.unwrap().is_none());

        // Long (30-day) camera: 5 days is well inside the window, retained.
        assert!(segs.get(long_seg.id).await.unwrap().is_some());
        let long_key = StorageKey::new(long_seg.storage_key.clone()).unwrap();
        assert!(storage.head(&long_key).await.unwrap().is_some());

        // Keep-forever (0) camera: retained regardless of age.
        assert!(segs.get(forever_seg.id).await.unwrap().is_some());
        let forever_key = StorageKey::new(forever_seg.storage_key.clone()).unwrap();
        assert!(storage.head(&forever_key).await.unwrap().is_some());
    }

    /// Fake pressure source: reports `initial` until the first `resample`,
    /// then `after_resample` — deterministic eviction-loop driving.
    struct FakePressure {
        free: std::sync::atomic::AtomicU64,
        after_resample: u64,
    }

    impl FakePressure {
        fn new(initial: u64, after_resample: u64) -> Arc<Self> {
            Arc::new(Self {
                free: std::sync::atomic::AtomicU64::new(initial),
                after_resample,
            })
        }
    }

    impl falcon_storage::DiskPressure for FakePressure {
        fn min_free_bytes(&self) -> Option<u64> {
            Some(self.free.load(std::sync::atomic::Ordering::Relaxed))
        }
        fn resample(&self) {
            self.free
                .store(self.after_resample, std::sync::atomic::Ordering::Relaxed);
        }
    }

    struct EvictionFixture {
        sweeper: RetentionSweeper,
        segments: Arc<dyn SegmentRepo>,
        old_segments: Vec<Segment>,
        active_segments: Vec<Segment>,
        health_sub: falcon_core::EventStream,
    }

    /// Seed 4 old segments in a *completed* recording and 2 fresh ones in an
    /// *active* recording, wire eviction with the given pressure numbers.
    async fn eviction_fixture(
        pressure: Arc<FakePressure>,
        watermark: u64,
        hysteresis: u64,
    ) -> EvictionFixture {
        use falcon_core::{BroadcastEventBus, EventBus, HealthSignal};

        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let cam_repo = SqlxCameraRepo::new(pool.clone());
        let cam_id = CameraId::new();
        insert_camera(&cam_repo, cam_id).await;
        let rec_repo = SqlxRecordingRepo::new(pool.clone());
        let ended_rid = rec_repo
            .start(
                cam_id,
                Timestamp::now() - SignedDuration::from_hours(24 * 2),
            )
            .await
            .unwrap()
            .id;
        rec_repo
            .end(
                ended_rid,
                Timestamp::now() - SignedDuration::from_hours(24 * 1),
                {
                    use falcon_db::RecordingStatus;
                    RecordingStatus::Completed
                },
            )
            .await
            .unwrap();
        let active_rid = rec_repo.start(cam_id, Timestamp::now()).await.unwrap().id;

        let segs: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool.clone()));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let mut old_segments = Vec::new();
        for i in 0..4 {
            old_segments.push(
                seed_segment(segs.as_ref(), storage.as_ref(), cam_id, ended_rid, i, 30).await,
            );
        }
        let mut active_segments = Vec::new();
        for i in 0..2 {
            active_segments.push(
                seed_segment(
                    segs.as_ref(),
                    storage.as_ref(),
                    cam_id,
                    active_rid,
                    10 + i,
                    0,
                )
                .await,
            );
        }

        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let health_sub = bus.subscribe();
        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: vec![CameraRetention {
                    camera_id: cam_id,
                    retention_days: 0, // keep forever — eviction must ignore this
                }],
                sweep_interval: Duration::from_secs(3600),
                max_per_sweep: 100,
            },
            storage,
            segs.clone(),
        )
        .with_eviction(
            pressure as Arc<dyn falcon_storage::DiskPressure>,
            EvictionConfig {
                watermark_bytes: watermark,
                hysteresis_bytes: hysteresis,
            },
            HealthSignal::new("storage:disk", bus),
        );
        EvictionFixture {
            sweeper,
            segments: segs,
            old_segments,
            active_segments,
            health_sub,
        }
    }

    async fn health_statuses(sub: &mut falcon_core::EventStream) -> Vec<falcon_core::HealthStatus> {
        use futures::StreamExt as _;
        let mut out = Vec::new();
        while let Ok(Some(evt)) = tokio::time::timeout(Duration::from_millis(20), sub.next()).await
        {
            if let falcon_core::EventPayload::SystemHealth(h) = evt.payload {
                assert_eq!(h.component, "storage:disk");
                out.push(h.status);
            }
        }
        out
    }

    /// S52: below the watermark, the oldest *ended* segments are evicted —
    /// ignoring retention_days — active-recording segments survive, and
    /// clearing watermark + hysteresis recovers the `storage:disk`
    /// component.
    #[tokio::test]
    async fn eviction_frees_oldest_ended_and_recovers() {
        // Start at 500 free (watermark 1000); after evicting, resample
        // reports 2000 ≥ target 1500 → stop + recover.
        let mut f = eviction_fixture(FakePressure::new(500, 2000), 1000, 500).await;
        let evicted = f.sweeper.evict_if_pressured().await.unwrap();
        assert_eq!(evicted, 4, "all ended segments evicted in one batch");
        for seg in &f.old_segments {
            assert!(f.segments.get(seg.id).await.unwrap().is_none());
        }
        for seg in &f.active_segments {
            assert!(
                f.segments.get(seg.id).await.unwrap().is_some(),
                "active-recording segments must never be evicted"
            );
        }
        use falcon_core::HealthStatus;
        assert_eq!(
            health_statuses(&mut f.health_sub).await,
            vec![HealthStatus::Degraded, HealthStatus::Up]
        );
    }

    /// S52: candidates exhausted while still below target — eviction stops
    /// (loudly), stays degraded, and never touches active recordings.
    #[tokio::test]
    async fn eviction_stops_when_candidates_run_out() {
        // Even after resample, free (900) stays below target (1500).
        let mut f = eviction_fixture(FakePressure::new(500, 900), 1000, 500).await;
        let evicted = f.sweeper.evict_if_pressured().await.unwrap();
        assert_eq!(evicted, 4);
        for seg in &f.active_segments {
            assert!(f.segments.get(seg.id).await.unwrap().is_some());
        }
        use falcon_core::HealthStatus;
        // Degraded only — no recovery while still below the watermark.
        assert_eq!(
            health_statuses(&mut f.health_sub).await,
            vec![HealthStatus::Degraded]
        );
    }

    /// S52: above the watermark nothing is deleted.
    #[tokio::test]
    async fn no_eviction_above_watermark() {
        let mut f = eviction_fixture(FakePressure::new(5_000, 5_000), 1000, 500).await;
        let evicted = f.sweeper.evict_if_pressured().await.unwrap();
        assert_eq!(evicted, 0);
        for seg in f.old_segments.iter().chain(&f.active_segments) {
            assert!(f.segments.get(seg.id).await.unwrap().is_some());
        }
        assert!(health_statuses(&mut f.health_sub).await.is_empty());
    }

    #[tokio::test]
    async fn all_cameras_keep_forever_disables_sweep() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let segs: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: vec![CameraRetention {
                    camera_id: CameraId::new(),
                    retention_days: 0,
                }],
                sweep_interval: Duration::from_secs(60),
                max_per_sweep: 10,
            },
            storage,
            segs,
        );
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            token.cancel();
        });
        sweeper.run(cancel).await.unwrap();
    }
}
