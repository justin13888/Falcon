//! Retention sweeper: deletes segments older than the per-camera window.

use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use falcon_core::CameraId;
use falcon_db::{Segment, SegmentRepo};
use falcon_storage::{Storage, StorageKey};
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::error::StreamError;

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

pub struct RetentionSweeper {
    config: RetentionConfig,
    storage: Arc<dyn Storage>,
    segments: Arc<dyn SegmentRepo>,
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
        }
    }

    /// Run the sweeper until `cancel` fires.
    #[instrument(skip_all)]
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), StreamError> {
        if !self.config.enabled() {
            info!("retention disabled (every camera keeps segments forever)");
            cancel.cancelled().await;
            return Ok(());
        }
        info!(
            cameras = self.config.cameras.len(),
            interval_secs = self.config.sweep_interval.as_secs(),
            "retention sweeper started"
        );
        let mut ticker = tokio::time::interval(self.config.sweep_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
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
            }
        }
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
            let cutoff = Utc::now() - ChronoDuration::days(i64::from(cam.retention_days));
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
            started_at: Utc::now() - ChronoDuration::days(age_days),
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
            .start(cam_id, Utc::now() - ChronoDuration::days(40))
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
            .start(short_cam, Utc::now() - ChronoDuration::days(6))
            .await
            .unwrap()
            .id;
        let long_rid = rec_repo
            .start(long_cam, Utc::now() - ChronoDuration::days(6))
            .await
            .unwrap()
            .id;
        let forever_rid = rec_repo
            .start(forever_cam, Utc::now() - ChronoDuration::days(6))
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
