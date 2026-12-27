//! Recording wiring: what a crash left unfinished, and the retention, orphan
//! and chunk sweepers. Cameras are started by the reconciler
//! (`crate::reconciler`).

use std::sync::Arc;

use falcon_core::{EventBus, FalconConfig, GracefulShutdown, spawn_supervised};
use falcon_db::Repositories;
use falcon_record::{
    CameraRecordingPolicies, OrphanConfig, OrphanSweeper, RetentionConfig, RetentionSweeper,
};
use falcon_storage::{ChunkStore, DiskMonitor, Storage, StoreIdentities};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::cluster::Cluster;

/// Settle what a crash left open, before any camera starts. A failure is
/// logged, not fatal: recording new footage outranks tidying old. The chunk
/// sweeper retries the chunks and recordings, the next boot the rest.
pub(super) async fn recover(media: &ChunkStore, repos: &Repositories) {
    // Chunks first (adr/0036): a recording ends where the last segment left
    // of it does (adr/0092).
    let chunks = falcon_record::recover_open_chunks(
        media,
        repos.chunks.as_ref(),
        repos.segments.as_ref(),
        repos.recordings.as_ref(),
    );
    if let Err(e) = chunks.await {
        error!(error = %e, "chunk recovery failed; the chunk sweep retries it");
    }
    match falcon_record::fail_abandoned_recordings(media, repos.recordings.as_ref()).await {
        Ok(0) => {}
        Ok(ended) => warn!(ended, "ended recordings that were cut short"),
        Err(e) => error!(error = %e, "recording recovery failed; the chunk sweep retries it"),
    }
    // Review items of every camera no other server records, including ones
    // since removed, are closed before analysis starts (adr/0047, adr/0075).
    // Each analyzer also sweeps its own camera as it starts.
    match repos.reviews.close_unowned().await {
        Ok(0) => {}
        Ok(closed) => warn!(closed, "closed review items left open at shutdown"),
        Err(e) => error!(error = %e, "review item recovery failed; retrying at next boot"),
    }
}

/// Start the `retention-sweeper` task, with eviction for the primary disk
/// (`storage.disk_evict_enabled`) and for `storage.store_quota_bytes`.
pub(super) fn spawn_retention_sweeper(
    config: &FalconConfig,
    storage: &Arc<dyn Storage>,
    stores: &StoreIdentities,
    repos: &Repositories,
    disk_monitor: &Option<Arc<DiskMonitor>>,
    event_bus: &Arc<dyn EventBus>,
    cluster: &Arc<Cluster>,
    shutdown: &GracefulShutdown,
) -> JoinHandle<()> {
    let duty = cluster.clone();
    let sweeper = retention_sweeper(config, storage, stores, repos, disk_monitor, event_bus)
        // One of several servers sweeps for all: two would delete twice the
        // footage a full store needs gone (adr/0075).
        .while_on_duty(move || duty.share().leads);
    let sweeper = Arc::new(sweeper);
    let sweep_cancel = shutdown.child_token();
    spawn_supervised("retention-sweeper", shutdown.clone(), move || {
        let (sweeper, cancel) = (sweeper.clone(), sweep_cancel.clone());
        async move { sweeper.run(cancel).await }
    })
}

/// The sweeper [`spawn_retention_sweeper`] runs.
pub(super) fn retention_sweeper(
    config: &FalconConfig,
    storage: &Arc<dyn Storage>,
    stores: &StoreIdentities,
    repos: &Repositories,
    disk_monitor: &Option<Arc<DiskMonitor>>,
    event_bus: &Arc<dyn EventBus>,
) -> RetentionSweeper {
    // Retention sweeper (adr/0066): one supervised task sweeping every
    // camera row each tick by its stored recording settings, read afresh
    // every sweep, or keep-forever for a camera with none (adr/0046). The
    // same task evicts footage, ignoring every setting but no hold, for each
    // limit configured: free space on the primary store's disk, if it is on
    // one, and the store quota (adr/0066).
    let policies = CameraRecordingPolicies::new(repos.cameras.clone());
    let mut sweeper = RetentionSweeper::new(
        RetentionConfig::new(config.storage.chunk_duration),
        Arc::new(policies),
        storage.clone(),
        repos.chunks.clone(),
        repos.reviews.clone(),
    )
    .with_identities(stores.clone())
    .with_stills(repos.stills.clone())
    .with_activity(repos.activity.clone())
    .with_plates(repos.detections.clone());
    let eviction = falcon_record::EvictionConfig {
        horizon: config.storage.evict_horizon,
        watermark_bytes: config.storage.disk_min_free_bytes,
        hysteresis_bytes: config.storage.disk_evict_hysteresis_bytes,
    };
    let disk = super::wire_storage::primary_pressure(config, disk_monitor);
    let on_disk = disk.is_some();
    match (disk, config.storage.disk_evict_enabled) {
        (Some(disk), true) => {
            sweeper = sweeper.with_disk_eviction(disk, eviction.clone(), event_bus.clone());
        }
        (Some(_), false) => {
            info!(
                "disk eviction disabled (storage.disk_evict_enabled = false); \
                 a filling disk shows only in the disk gauges"
            );
        }
        (None, _) => {}
    }
    match config.storage.store_quota_bytes {
        0 if !on_disk => {
            info!(
                "no storage.store_quota_bytes: object storage reports no free \
                 space, so footage is bounded only by the cameras' recording settings"
            );
        }
        0 => {}
        quota => sweeper = sweeper.with_store_quota(quota, eviction, event_bus.clone()),
    }
    sweeper
}

/// Start the `orphan-sweeper` task unless `storage.orphan_sweep_enabled` is
/// off.
pub(super) fn spawn_orphan_sweeper(
    config: &FalconConfig,
    storage: &Arc<dyn Storage>,
    stores: &StoreIdentities,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    // Orphan reconciliation: collects storage objects under `cameras/` that no
    // DB row references (crash-mid-put garbage). One pass shortly after boot,
    // then every `storage.orphan_sweep_interval`.
    if config.storage.orphan_sweep_enabled {
        let orphan_cancel = shutdown.child_token();
        let orphan_sweeper = Arc::new(orphan_sweeper(config, storage, stores, repos));
        Some(spawn_supervised(
            "orphan-sweeper",
            shutdown.clone(),
            move || {
                let (sweeper, cancel) = (orphan_sweeper.clone(), orphan_cancel.clone());
                async move { sweeper.run(cancel).await }
            },
        ))
    } else {
        info!("orphan sweep disabled (storage.orphan_sweep_enabled = false)");
        None
    }
}

/// The sweeper [`spawn_orphan_sweeper`] runs.
pub(super) fn orphan_sweeper(
    config: &FalconConfig,
    storage: &Arc<dyn Storage>,
    stores: &StoreIdentities,
    repos: &Repositories,
) -> OrphanSweeper {
    OrphanSweeper::new(
        OrphanConfig {
            grace: config.storage.orphan_grace,
            sweep_interval: config.storage.orphan_sweep_interval,
            max_delete_per_sweep: config.storage.orphan_max_delete_per_sweep,
        },
        storage.clone(),
        repos.chunks.clone(),
        repos.recordings.clone(),
    )
    .with_identities(stores.clone())
}

/// How often the chunk sweeper retries the seal of open chunks no recorder
/// holds. A minute matches the default chunk length: a chunk whose seal
/// failed waits about one chunk before it is retried.
const CHUNK_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Start the `chunk-sweeper` task: every [`CHUNK_SWEEP_INTERVAL`] it does
/// one [`sweep_unowned`].
pub(super) fn spawn_chunk_sweeper(
    media: &Arc<ChunkStore>,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> JoinHandle<()> {
    let (media, repos) = (media.clone(), repos.clone());
    let cancel = shutdown.child_token();
    spawn_supervised("chunk-sweeper", shutdown.clone(), move || {
        let (media, repos, cancel) = (media.clone(), repos.clone(), cancel.clone());
        async move {
            let mut interval = tokio::time::interval(CHUNK_SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Boot recovery has just run; the first pass waits one interval.
            interval.tick().await;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => sweep_unowned(&media, &repos).await,
                }
            }
        }
    })
}

/// Seal the open chunks no recorder claims, such as one whose seal failed
/// during a backend outage (adr/0036), so they leave the spool and reach
/// retention without waiting for a restart, then end the recordings no
/// recorder is making (adr/0092). What fails is logged and retried by the
/// next pass.
async fn sweep_unowned(media: &ChunkStore, repos: &Repositories) {
    let recordings = repos.recordings.as_ref();
    let (chunks, segments) = (repos.chunks.as_ref(), repos.segments.as_ref());
    if let Err(e) = falcon_record::retry_unowned_chunks(media, chunks, segments, recordings).await {
        warn!(error = %e, "chunk sweep failed; retrying next interval");
    }
    if let Err(e) = falcon_record::fail_abandoned_recordings(media, recordings).await {
        warn!(error = %e, "recording sweep failed; retrying next interval");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use falcon_core::ReplicaId;
    use falcon_db::{Chunk, ChunkState, ChunkTier, RecordingStatus};
    use falcon_storage::{ContentType, Spool, StorageKey};
    use jiff::{SignedDuration, Timestamp};
    use testkit::{ConfigBuilder, TestInfra};

    use super::*;

    /// Issue #152: a recording nobody is making is ended as the server boots
    /// and by its sweep, and one being made by neither.
    #[tokio::test]
    async fn a_recording_nobody_makes_is_ended_at_boot_and_by_the_sweep() {
        let infra = TestInfra::new().await.unwrap();
        let recordings = &infra.repos.recordings;
        let media = ChunkStore::new(infra.storage.clone(), Spool::memory());
        let camera = infra.insert_camera("porch").await.unwrap();
        let start = async || {
            let started = recordings.start(camera, Timestamp::now()).await;
            started.unwrap()
        };
        let live = start().await;
        let _claim = media.claim_recording(live.id);

        let left = start().await;
        recover(&media, &infra.repos).await;
        let panicked = start().await;
        sweep_unowned(&media, &infra.repos).await;
        for cut_short in [left, panicked] {
            let ended = recordings.get(cut_short.id).await.unwrap().unwrap();
            assert_eq!(ended.status, RecordingStatus::Failed);
            assert_eq!(ended.ended_at, Some(cut_short.started_at));
        }
        assert_eq!(recordings.get(live.id).await.unwrap(), Some(live));
    }

    /// Issue #46: of two servers on one database only the one that leads
    /// sweeps, and the other does once it leads.
    #[tokio::test]
    async fn only_the_leading_server_sweeps() {
        let infra = TestInfra::new().await.unwrap();
        let (chunks, storage) = (&infra.repos.chunks, &infra.storage);
        let camera_id = infra.insert_camera("porch").await.unwrap();
        let ended_at = Timestamp::now();
        let started_at = ended_at - SignedDuration::from_mins(1);
        let recording = infra.repos.recordings.start(camera_id, started_at).await;
        let key = StorageKey::new("cameras/porch/chunk").unwrap();
        let chunk = Chunk {
            storage_key: key.as_str().to_owned(),
            recording_id: recording.unwrap().id,
            camera_id,
            started_at,
            ended_at: started_at,
            size_bytes: 0,
            state: ChunkState::Open,
            motion: false,
            tier: ChunkTier::Pending,
        };
        chunks.open(&chunk).await.unwrap();
        let bytes = vec![0; 100].into();
        let stored = storage.put(&key, bytes, ContentType::octet_stream()).await;
        stored.unwrap();
        chunks
            .seal(key.as_str(), ended_at, 100, false)
            .await
            .unwrap();
        let left = async || chunks.get(key.as_str()).await.unwrap().is_some();

        // Over its quota, so whoever sweeps evicts the chunk at once.
        let mut config = ConfigBuilder::in_memory().build();
        config.storage.store_quota_bytes = 50;
        let member = || {
            let leases = infra.repos.camera_leases.clone();
            Cluster::shared(leases, ReplicaId::new(), None, Duration::from_secs(60))
        };
        let (a, b) = (member(), member());
        a.beat_now().await;
        b.beat_now().await;
        a.beat_now().await;
        let (leading, other) = if a.share().leads { (a, b) } else { (b, a) };
        assert!(leading.share().leads && !other.share().leads);

        let shutdown = GracefulShutdown::new();
        let sweep = |cluster, shutdown| {
            let stores = StoreIdentities::default();
            let (repos, bus) = (&infra.repos, &infra.bus);
            spawn_retention_sweeper(
                &config, storage, &stores, repos, &None, bus, cluster, shutdown,
            )
        };
        let idle = sweep(&other, &shutdown);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(left().await, "it does not lead");
        shutdown.trigger();
        idle.await.unwrap();

        leading.leave_now().await;
        other.beat_now().await;
        assert!(other.share().leads);
        let shutdown = GracefulShutdown::new();
        let busy = sweep(&other, &shutdown);
        while left().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        shutdown.trigger();
        busy.await.unwrap();
    }
}
