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

/// Start the `retention-sweeper` task (with disk-pressure eviction when a
/// disk monitor exists and `storage.disk_evict_enabled`).
pub(super) fn spawn_retention_sweeper(
    config: &FalconConfig,
    storage: &Arc<dyn Storage>,
    stores: &StoreIdentities,
    repos: &Repositories,
    disk_monitor: &Option<Arc<DiskMonitor>>,
    event_bus: &Arc<dyn EventBus>,
    shutdown: &GracefulShutdown,
) -> JoinHandle<()> {
    let sweeper = Arc::new(retention_sweeper(
        config,
        storage,
        stores,
        repos,
        disk_monitor,
        event_bus,
    ));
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
    // every sweep, or keep-forever for a camera with none (adr/0046). When
    // `storage.disk_evict_enabled` and a disk monitor exists, the same task
    // also runs the emergency disk-pressure eviction loop (oldest-first,
    // ignoring every setting, `storage:disk` health component).
    let policies = CameraRecordingPolicies::new(repos.cameras.clone());
    let mut sweeper = RetentionSweeper::new(
        RetentionConfig::new(config.storage.chunk_duration),
        Arc::new(policies),
        storage.clone(),
        repos.chunks.clone(),
        repos.reviews.clone(),
    )
    .with_identities(stores.clone())
    .with_stills(repos.stills.clone());
    match (&disk_monitor, config.storage.disk_evict_enabled) {
        (Some(monitor), true) => {
            sweeper = sweeper.with_eviction(
                monitor.clone() as Arc<dyn falcon_storage::DiskPressure>,
                falcon_record::EvictionConfig {
                    watermark_bytes: config.storage.disk_min_free_bytes,
                    hysteresis_bytes: config.storage.disk_evict_hysteresis_bytes,
                },
                falcon_core::HealthSignal::new("storage:disk", event_bus.clone()),
            );
        }
        (Some(_), false) => {
            info!(
                "disk-pressure eviction disabled (storage.disk_evict_enabled = false); \
                 below-watermark pressure shows only in the disk gauges"
            );
        }
        (None, _) => {}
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
