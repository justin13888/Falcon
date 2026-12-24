//! Recording wiring: the retention, orphan and chunk sweepers. Cameras are
//! started by the reconciler (`crate::reconciler`).

use std::sync::Arc;

use falcon_core::{EventBus, FalconConfig, GracefulShutdown, spawn_supervised};
use falcon_db::Repositories;
use falcon_record::{
    CameraRecordingPolicies, OrphanConfig, OrphanSweeper, RetentionConfig, RetentionSweeper,
};
use falcon_storage::{ChunkStore, DiskMonitor, Storage, StoreIdentities};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::cluster::Cluster;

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
    // Retention sweeper (adr/0044): one supervised task sweeping every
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
    .with_activity(repos.activity.clone());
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
    // Orphan reconciliation ([stream/retention]): collects storage objects
    // under `cameras/` that no DB row references (crash-mid-put garbage).
    // One pass shortly after boot, then every `storage.orphan_sweep_interval`.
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

/// Start the `chunk-sweeper` task: every [`CHUNK_SWEEP_INTERVAL`] it seals
/// the open chunks no recorder claims, such as one whose seal failed during
/// a backend outage (adr/0036), so they leave the spool and reach retention
/// without waiting for a restart. A failed pass is logged and retried.
pub(super) fn spawn_chunk_sweeper(
    media: &Arc<ChunkStore>,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> JoinHandle<()> {
    let media = media.clone();
    let chunks = repos.chunks.clone();
    let segments = repos.segments.clone();
    let cancel = shutdown.child_token();
    spawn_supervised("chunk-sweeper", shutdown.clone(), move || {
        let (media, chunks, segments) = (media.clone(), chunks.clone(), segments.clone());
        let cancel = cancel.clone();
        async move {
            let mut interval = tokio::time::interval(CHUNK_SWEEP_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Boot recovery has just run; the first pass waits one interval.
            interval.tick().await;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        if let Err(e) = falcon_record::retry_unowned_chunks(
                            &media,
                            chunks.as_ref(),
                            segments.as_ref(),
                        )
                        .await
                        {
                            warn!(error = %e, "chunk sweep failed; retrying next interval");
                        }
                    }
                }
            }
        }
    })
}
