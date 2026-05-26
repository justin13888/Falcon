//! Retention sweeper: deletes segments older than the per-camera window.

use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use falcon_db::{Segment, SegmentRepo};
use falcon_storage::{Storage, StorageKey};
use metrics::counter;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, warn};

use crate::error::StreamError;

/// Tunables for the sweeper.
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    /// Delete segments older than this. `Duration::ZERO` disables retention.
    pub keep_for: ChronoDuration,
    /// How often to run a sweep.
    pub sweep_interval: Duration,
    /// Maximum segments deleted per sweep pass.
    pub max_per_sweep: u32,
}

impl RetentionConfig {
    #[must_use]
    pub fn from_days(days: u32, sweep_interval: Duration) -> Self {
        Self {
            keep_for: ChronoDuration::days(i64::from(days)),
            sweep_interval,
            max_per_sweep: 200,
        }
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
            .field("keep_for_secs", &self.config.keep_for.num_seconds())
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
        if self.config.keep_for <= ChronoDuration::zero() {
            info!("retention disabled (keep_for = 0)");
            cancel.cancelled().await;
            return Ok(());
        }
        info!(
            keep_for_secs = self.config.keep_for.num_seconds(),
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
        let cutoff = Utc::now() - self.config.keep_for;
        let expired = self
            .segments
            .list_expired(cutoff, self.config.max_per_sweep)
            .await?;
        let mut deleted = 0usize;
        for seg in expired {
            if let Err(e) = self.delete_one(&seg).await {
                warn!(
                    error = %e,
                    storage_key = %seg.storage_key,
                    "failed to delete expired segment; will retry next sweep"
                );
                continue;
            }
            counter!("falcon_retention_deleted_total").increment(1);
            deleted += 1;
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
                keep_for: ChronoDuration::days(7),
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
    async fn keep_for_zero_disables_sweep() {
        let pool = Pool::connect_in_memory_for_tests().await.unwrap();
        let segs: Arc<dyn SegmentRepo> = Arc::new(SqlxSegmentRepo::new(pool));
        let storage: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let sweeper = RetentionSweeper::new(
            RetentionConfig {
                keep_for: ChronoDuration::zero(),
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
