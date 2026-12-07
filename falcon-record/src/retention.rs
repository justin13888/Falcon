//! Retention sweeper: deletes whole chunks that ended before the per-camera
//! window (adr/0008), plus the emergency disk-pressure eviction loop
//! (oldest-first, ignoring `retention_days`) that keeps recording alive when
//! the disk runs out. Only sealed chunks are ever deleted: an open chunk is
//! still being written.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{CameraId, HealthSignal};
use falcon_db::{CameraRepo, Chunk, ChunkRepo};
use falcon_storage::{DiskPressure, Storage, StorageKey};
use jiff::{SignedDuration, Timestamp};
use metrics::{counter, gauge};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::error::RecordError;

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

/// One camera's retention window.
#[derive(Debug, Clone, Copy)]
pub struct CameraRetention {
    pub camera_id: CameraId,
    /// Days to keep this camera's footage. `0` keeps it forever (the camera
    /// is skipped every sweep).
    pub retention_days: u32,
}

/// Where the sweeper reads each camera's window from, once per sweep, so a
/// camera added or a window changed while the server runs takes effect at
/// the next sweep (adr/0044).
#[async_trait]
pub trait RetentionWindows: Send + Sync {
    /// Every camera's current window.
    ///
    /// # Errors
    ///
    /// The store could not be read; the sweep is skipped and retried.
    async fn windows(&self) -> Result<Vec<CameraRetention>, RecordError>;
}

/// A fixed set of windows.
#[async_trait]
impl RetentionWindows for Vec<CameraRetention> {
    async fn windows(&self) -> Result<Vec<CameraRetention>, RecordError> {
        Ok(self.clone())
    }
}

/// The windows the stored cameras carry (`retention_days` in each camera's
/// settings).
#[async_trait]
impl RetentionWindows for Arc<dyn CameraRepo> {
    async fn windows(&self) -> Result<Vec<CameraRetention>, RecordError> {
        const PAGE: u32 = 500;
        let mut windows = Vec::new();
        let mut offset = 0;
        loop {
            let rows = self.list(PAGE, offset).await?;
            let full = rows.len() == PAGE as usize;
            for row in rows {
                // A camera deleted mid-listing has no window left to apply.
                if let Some(record) = self.get_record(row.id).await? {
                    windows.push(CameraRetention {
                        camera_id: row.id,
                        retention_days: record.settings.retention_days,
                    });
                }
            }
            if !full {
                return Ok(windows);
            }
            offset += PAGE;
        }
    }
}

/// Tunables for the sweeper.
#[derive(Clone)]
pub struct RetentionConfig {
    /// Per-camera retention windows, read every sweep. A camera with
    /// `retention_days = 0` keeps its footage forever.
    pub cameras: Arc<dyn RetentionWindows>,
    /// How often to run a sweep.
    pub sweep_interval: Duration,
    /// Maximum chunks deleted per sweep pass, shared across all cameras.
    pub max_per_sweep: u32,
}

impl RetentionConfig {
    /// Build a config over `cameras`. `max_per_sweep` defaults to 200.
    #[must_use]
    pub fn new(cameras: Arc<dyn RetentionWindows>, sweep_interval: Duration) -> Self {
        Self {
            cameras,
            sweep_interval,
            max_per_sweep: 200,
        }
    }
}

impl std::fmt::Debug for RetentionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetentionConfig")
            .field("sweep_interval", &self.sweep_interval)
            .field("max_per_sweep", &self.max_per_sweep)
            .finish_non_exhaustive()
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
    chunks: Arc<dyn ChunkRepo>,
    eviction: Option<EvictionState>,
}

impl std::fmt::Debug for RetentionSweeper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetentionSweeper")
            .field("interval", &self.config.sweep_interval)
            .finish()
    }
}

impl RetentionSweeper {
    #[must_use]
    pub fn new(
        config: RetentionConfig,
        storage: Arc<dyn Storage>,
        chunks: Arc<dyn ChunkRepo>,
    ) -> Self {
        Self {
            config,
            storage,
            chunks,
            eviction: None,
        }
    }

    /// Install emergency disk-pressure eviction: when `pressure` reports
    /// free bytes below the watermark, the sweeper evicts the oldest sealed
    /// chunks — regardless of `retention_days` — until free space clears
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
    /// Oldest sealed chunks go first, whatever their recording's status:
    /// a sealed chunk is finished footage, and a continuous recording that
    /// runs for weeks must be evictable too. `retention_days` is
    /// deliberately ignored (D5), and open chunks are never touched.
    /// Pressure is re-sampled between small batches so eviction stops as
    /// soon as free space clears `watermark + hysteresis`. Unknown pressure
    /// (no successful sample) never evicts.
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
            "disk below watermark; evicting oldest sealed chunks"
        );

        let target = ev
            .config
            .watermark_bytes
            .saturating_add(ev.config.hysteresis_bytes);
        let mut evicted = 0usize;
        while evicted < EVICTION_PASS_CAP {
            let batch = self.chunks.list_oldest_sealed(EVICTION_BATCH).await?;
            if batch.is_empty() {
                error!(
                    "disk below watermark but no evictable chunks remain \
                     (only open chunks or non-footage data left)"
                );
                break;
            }
            for chunk in batch {
                if evicted >= EVICTION_PASS_CAP {
                    break;
                }
                if let Err(e) = self.delete_one(&chunk).await {
                    warn!(error = %e, storage_key = %chunk.storage_key,
                        "failed to evict chunk; will retry");
                    continue;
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

    /// Run one sweep pass. Public for tests + manual `falcon retention sweep`.
    #[instrument(skip(self))]
    pub async fn sweep_once(&self) -> Result<usize, RecordError> {
        let mut budget = self.config.max_per_sweep;
        let mut deleted = 0usize;
        for cam in self.config.cameras.windows().await? {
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
                .chunks
                .list_expired_for_camera(cam.camera_id, cutoff, budget)
                .await?;
            // The per-sweep cap is a shared budget: every row fetched counts
            // against it so a single pass's storage/DB load stays bounded
            // across the whole fleet.
            budget = budget.saturating_sub(u32::try_from(expired.len()).unwrap_or(u32::MAX));
            for chunk in expired {
                if let Err(e) = self.delete_one(&chunk).await {
                    warn!(
                        error = %e,
                        camera_id = %cam.camera_id,
                        storage_key = %chunk.storage_key,
                        "failed to delete expired chunk; will retry next sweep"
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

    /// Delete one chunk: its object, then its row, which takes its fragment
    /// rows with it. A failure between the two leaves a row whose object is
    /// gone, which the next sweep deletes again (deletes are idempotent).
    async fn delete_one(&self, chunk: &Chunk) -> Result<(), RecordError> {
        let key = StorageKey::new(chunk.storage_key.clone())?;
        self.storage.delete(&key).await?;
        self.chunks.delete(&chunk.storage_key).await?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use bytes::Bytes;
    use falcon_core::{CameraId, RecordingId, SegmentId};
    use falcon_db::{
        ChunkState, Pool, RecordingRepo, Segment, SegmentRepo, SqlxCameraRepo, SqlxChunkRepo,
        SqlxRecordingRepo, SqlxSegmentRepo,
    };
    use falcon_storage::{ContentType, OpendalStorage};

    use super::*;
    use crate::test_helpers::insert_camera;

    /// The repositories and backend one test seeds into.
    struct Fixture {
        pool: Pool,
        chunks: Arc<dyn ChunkRepo>,
        segments: Arc<dyn SegmentRepo>,
        storage: Arc<dyn Storage>,
    }

    impl Fixture {
        async fn new() -> Self {
            let pool = Pool::connect_in_memory_for_tests().await.unwrap();
            Self {
                chunks: Arc::new(SqlxChunkRepo::new(pool.clone())),
                segments: Arc::new(SqlxSegmentRepo::new(pool.clone())),
                storage: Arc::new(OpendalStorage::memory().unwrap()),
                pool,
            }
        }

        /// One chunk of one fragment that ended `age_days` ago: sealed and
        /// uploaded, or open (no object yet).
        async fn seed_chunk(
            &self,
            camera_id: CameraId,
            recording_id: RecordingId,
            seq: u64,
            age_days: i64,
            state: ChunkState,
        ) -> (Chunk, Segment) {
            let key = format!("c/{camera_id}/chunk-{seq:08}.chunk");
            let ended_at = Timestamp::now() - SignedDuration::from_hours(24 * age_days);
            let started_at = ended_at - SignedDuration::from_secs(2);
            let chunk = Chunk {
                storage_key: key.clone(),
                recording_id,
                camera_id,
                started_at,
                ended_at: started_at,
                size_bytes: 0,
                state: ChunkState::Open,
            };
            self.chunks.open(&chunk).await.unwrap();
            let seg = Segment {
                id: SegmentId::new(),
                recording_id,
                camera_id,
                sequence: seq,
                started_at,
                duration_seconds: 2.0,
                size_bytes: 1,
                storage_key: key.clone(),
                byte_offset: 0,
                content_type: "video/iso.segment".into(),
                is_keyframe_aligned: true,
            };
            self.segments.insert(&seg).await.unwrap();
            if state == ChunkState::Sealed {
                self.storage
                    .put(
                        &StorageKey::new(key.clone()).unwrap(),
                        Bytes::from_static(b"x"),
                        ContentType::octet_stream(),
                    )
                    .await
                    .unwrap();
                self.chunks.seal(&key, ended_at, 1).await.unwrap();
            }
            let chunk = self.chunks.get(&key).await.unwrap().unwrap();
            (chunk, seg)
        }

        async fn exists(&self, chunk: &Chunk, seg: &Segment) -> bool {
            let row = self.chunks.get(&chunk.storage_key).await.unwrap().is_some();
            let fragment = self.segments.get(seg.id).await.unwrap().is_some();
            let object = self
                .storage
                .head(&StorageKey::new(chunk.storage_key.clone()).unwrap())
                .await
                .unwrap()
                .is_some();
            assert_eq!(
                row, fragment,
                "a fragment row lives exactly as long as its chunk"
            );
            if chunk.state == ChunkState::Sealed {
                assert_eq!(row, object, "a sealed chunk's row and object go together");
            }
            row
        }
    }

    async fn camera_with_recording(f: &Fixture, age_days: i64) -> (CameraId, RecordingId) {
        let cam = CameraId::new();
        insert_camera(&SqlxCameraRepo::new(f.pool.clone()), cam).await;
        let rid = SqlxRecordingRepo::new(f.pool.clone())
            .start(
                cam,
                Timestamp::now() - SignedDuration::from_hours(24 * age_days),
            )
            .await
            .unwrap()
            .id;
        (cam, rid)
    }

    #[tokio::test]
    async fn sweep_deletes_expired_chunks_whole_and_only_them() {
        let f = Fixture::new().await;
        let (cam, rid) = camera_with_recording(&f, 40).await;
        let old = f.seed_chunk(cam, rid, 0, 40, ChunkState::Sealed).await;
        let fresh = f.seed_chunk(cam, rid, 1, 1, ChunkState::Sealed).await;
        // Open and as old as `old`: still being written, never retention's.
        let open = f.seed_chunk(cam, rid, 2, 40, ChunkState::Open).await;

        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: Arc::new(vec![CameraRetention {
                    camera_id: cam,
                    retention_days: 7,
                }]),
                sweep_interval: Duration::from_secs(60),
                max_per_sweep: 10,
            },
            f.storage.clone(),
            f.chunks.clone(),
        );
        assert_eq!(sweeper.sweep_once().await.unwrap(), 1);
        assert!(!f.exists(&old.0, &old.1).await);
        assert!(f.exists(&fresh.0, &fresh.1).await);
        assert!(f.exists(&open.0, &open.1).await);
    }

    #[tokio::test]
    async fn per_camera_retention_honors_each_window() {
        let f = Fixture::new().await;
        // Three cameras: 1-day, 30-day, and keep-forever (0) retention. Each
        // owns one chunk that ended 5 days ago.
        let (short_cam, short_rid) = camera_with_recording(&f, 6).await;
        let (long_cam, long_rid) = camera_with_recording(&f, 6).await;
        let (forever_cam, forever_rid) = camera_with_recording(&f, 6).await;
        let short = f
            .seed_chunk(short_cam, short_rid, 0, 5, ChunkState::Sealed)
            .await;
        let long = f
            .seed_chunk(long_cam, long_rid, 0, 5, ChunkState::Sealed)
            .await;
        let forever = f
            .seed_chunk(forever_cam, forever_rid, 0, 5, ChunkState::Sealed)
            .await;

        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: Arc::new(vec![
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
                ]),
                sweep_interval: Duration::from_secs(60),
                max_per_sweep: 100,
            },
            f.storage.clone(),
            f.chunks.clone(),
        );

        // Only the 1-day camera's 5-day-old chunk expires.
        assert_eq!(sweeper.sweep_once().await.unwrap(), 1);
        assert!(!f.exists(&short.0, &short.1).await);
        assert!(f.exists(&long.0, &long.1).await);
        assert!(f.exists(&forever.0, &forever.1).await);
    }

    /// The per-sweep budget counts chunks across the fleet; the remainder
    /// goes next sweep.
    #[tokio::test]
    async fn sweep_budget_caps_chunks_per_pass() {
        let f = Fixture::new().await;
        let (cam, rid) = camera_with_recording(&f, 40).await;
        for seq in 0..5 {
            f.seed_chunk(cam, rid, seq, 40, ChunkState::Sealed).await;
        }
        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: Arc::new(vec![CameraRetention {
                    camera_id: cam,
                    retention_days: 7,
                }]),
                sweep_interval: Duration::from_secs(60),
                max_per_sweep: 3,
            },
            f.storage.clone(),
            f.chunks.clone(),
        );
        assert_eq!(sweeper.sweep_once().await.unwrap(), 3);
        assert_eq!(sweeper.sweep_once().await.unwrap(), 2);
        assert_eq!(sweeper.sweep_once().await.unwrap(), 0);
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
        f: Fixture,
        sweeper: RetentionSweeper,
        /// Oldest first: four chunks of an ended recording, then two of the
        /// active one.
        sealed: Vec<(Chunk, Segment)>,
        /// The active recording's chunk still being written.
        open: (Chunk, Segment),
        health_sub: falcon_core::EventStream,
    }

    /// Seed 4 old sealed chunks in a *completed* recording, 2 fresh sealed
    /// chunks and 1 open chunk in an *active* recording, and wire eviction
    /// with the given pressure numbers.
    async fn eviction_fixture(
        pressure: Arc<FakePressure>,
        watermark: u64,
        hysteresis: u64,
    ) -> EvictionFixture {
        use falcon_core::{BroadcastEventBus, EventBus, HealthSignal};

        let f = Fixture::new().await;
        let (cam_id, ended_rid) = camera_with_recording(&f, 40).await;
        SqlxRecordingRepo::new(f.pool.clone())
            .end(
                ended_rid,
                Timestamp::now() - SignedDuration::from_hours(24 * 25),
                falcon_db::RecordingStatus::Completed,
            )
            .await
            .unwrap();
        let active_rid = SqlxRecordingRepo::new(f.pool.clone())
            .start(cam_id, Timestamp::now())
            .await
            .unwrap()
            .id;

        let mut sealed = Vec::new();
        for i in 0..4 {
            sealed.push(
                f.seed_chunk(cam_id, ended_rid, i, 30 - i as i64, ChunkState::Sealed)
                    .await,
            );
        }
        for i in 0..2 {
            sealed.push(
                f.seed_chunk(cam_id, active_rid, 10 + i, 0, ChunkState::Sealed)
                    .await,
            );
        }
        let open = f
            .seed_chunk(cam_id, active_rid, 20, 0, ChunkState::Open)
            .await;

        let bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(64));
        let health_sub = bus.subscribe();
        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: Arc::new(vec![CameraRetention {
                    camera_id: cam_id,
                    retention_days: 0, // keep forever — eviction must ignore this
                }]),
                sweep_interval: Duration::from_secs(3600),
                max_per_sweep: 100,
            },
            f.storage.clone(),
            f.chunks.clone(),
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
            f,
            sweeper,
            sealed,
            open,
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

    /// Below the watermark, the oldest sealed chunks are evicted one small
    /// batch at a time — ignoring retention_days — and eviction stops at the
    /// first batch that clears watermark + hysteresis, recovering the
    /// `storage:disk` component.
    #[tokio::test]
    async fn eviction_frees_the_oldest_batch_and_recovers() {
        // Start at 500 free (watermark 1000); after the first batch,
        // resample reports 2000 ≥ target 1500 → stop + recover.
        let mut e = eviction_fixture(FakePressure::new(500, 2000), 1000, 500).await;
        let evicted = e.sweeper.evict_if_pressured().await.unwrap();
        assert_eq!(evicted, EVICTION_BATCH as usize);
        let (gone, kept) = e.sealed.split_at(EVICTION_BATCH as usize);
        for (chunk, seg) in gone {
            assert!(!e.f.exists(chunk, seg).await, "oldest first");
        }
        for (chunk, seg) in kept {
            assert!(e.f.exists(chunk, seg).await, "eviction stops at the target");
        }
        use falcon_core::HealthStatus;
        assert_eq!(
            health_statuses(&mut e.health_sub).await,
            vec![HealthStatus::Degraded, HealthStatus::Up]
        );
    }

    /// Candidates exhausted while still below target — eviction takes every
    /// sealed chunk, an active recording's included, stops (loudly), stays
    /// degraded, and never touches the open chunk.
    #[tokio::test]
    async fn eviction_stops_when_sealed_chunks_run_out() {
        // Even after resample, free (900) stays below target (1500).
        let mut e = eviction_fixture(FakePressure::new(500, 900), 1000, 500).await;
        let evicted = e.sweeper.evict_if_pressured().await.unwrap();
        assert_eq!(evicted, e.sealed.len());
        for (chunk, seg) in &e.sealed {
            assert!(!e.f.exists(chunk, seg).await);
        }
        assert!(
            e.f.exists(&e.open.0, &e.open.1).await,
            "an open chunk is never evicted"
        );
        use falcon_core::HealthStatus;
        // Degraded only — no recovery while still below the watermark.
        assert_eq!(
            health_statuses(&mut e.health_sub).await,
            vec![HealthStatus::Degraded]
        );
    }

    /// Above the watermark nothing is deleted.
    #[tokio::test]
    async fn no_eviction_above_watermark() {
        let mut e = eviction_fixture(FakePressure::new(5_000, 5_000), 1000, 500).await;
        let evicted = e.sweeper.evict_if_pressured().await.unwrap();
        assert_eq!(evicted, 0);
        for (chunk, seg) in e.sealed.iter().chain(std::iter::once(&e.open)) {
            assert!(e.f.exists(chunk, seg).await);
        }
        assert!(health_statuses(&mut e.health_sub).await.is_empty());
    }

    #[tokio::test]
    async fn all_cameras_keep_forever_disables_sweep() {
        let f = Fixture::new().await;
        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                cameras: Arc::new(vec![CameraRetention {
                    camera_id: CameraId::new(),
                    retention_days: 0,
                }]),
                sweep_interval: Duration::from_secs(60),
                max_per_sweep: 10,
            },
            f.storage.clone(),
            f.chunks.clone(),
        );
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            token.cancel();
        });
        sweeper.run(cancel).await.unwrap();
    }

    /// adr/0044: the windows are the stored cameras' `retention_days`, read
    /// fresh, so a change made while the server runs applies at the next
    /// sweep; a camera with no settings stored keeps its footage forever.
    #[tokio::test]
    async fn stored_windows_follow_each_cameras_settings() {
        let f = Fixture::new().await;
        let repo: Arc<dyn CameraRepo> = Arc::new(SqlxCameraRepo::new(f.pool.clone()));
        let (a, b) = (CameraId::new(), CameraId::new());
        insert_camera(&SqlxCameraRepo::new(f.pool.clone()), a).await;
        insert_camera(&SqlxCameraRepo::new(f.pool.clone()), b).await;
        let windows = |w: Vec<CameraRetention>| {
            let mut w: Vec<(CameraId, u32)> = w
                .into_iter()
                .map(|c| (c.camera_id, c.retention_days))
                .collect();
            w.sort();
            w
        };
        let mut want = vec![(a, 0), (b, 0)];
        want.sort();
        assert_eq!(windows(repo.windows().await.unwrap()), want);

        let mut record = repo.get_record(a).await.unwrap().unwrap();
        record.settings.retention_days = 14;
        repo.update_record(&record).await.unwrap();
        let mut want = vec![(a, 14), (b, 0)];
        want.sort();
        assert_eq!(windows(repo.windows().await.unwrap()), want);
    }
}
