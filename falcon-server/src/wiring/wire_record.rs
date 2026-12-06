//! Recording wiring: reconciling configured and runtime-created cameras into
//! running chains, and the retention, orphan and chunk sweepers.

use std::sync::Arc;

use falcon_core::{
    Clock, EventBus, FalconConfig, GracefulShutdown, spawn_supervised, spawn_supervised_unit,
};
use falcon_db::Repositories;
use falcon_record::{CameraRecordingPolicies, RetentionConfig, RetentionSweeper};
use falcon_storage::{ChunkStore, DiskMonitor, Storage};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::WiringError;
use crate::camera_registry::CameraRegistry;

/// Reconcile every configured camera into the database and start its chain,
/// then restore the chains of runtime-created cameras.
pub(super) async fn start_cameras(
    config: &FalconConfig,
    repos: &Repositories,
    camera_registry: &Arc<CameraRegistry>,
    clock: &Arc<dyn Clock>,
) -> Result<(), WiringError> {
    for (label, cam_cfg) in &config.cameras {
        // Reconcile the configured camera into the database before anything
        // else touches it: `recordings`/`segments` rows FK-reference
        // `cameras`, and the supervisor's `set_state` must have a row to hit.
        // Config is the source of truth for identity/name/url/transport;
        // runtime state columns are left alone on update.
        let transport = match cam_cfg.transport {
            falcon_core::RtspTransport::Tcp => "tcp",
            falcon_core::RtspTransport::Udp => "udp",
        };
        match repos
            .cameras
            .get(cam_cfg.id)
            .await
            .map_err(WiringError::Database)?
        {
            None => {
                let now = clock.now();
                repos
                    .cameras
                    .create(&falcon_db::Camera {
                        id: cam_cfg.id,
                        name: cam_cfg.name.clone(),
                        url: cam_cfg.url.to_string(),
                        transport: transport.to_string(),
                        state: falcon_core::CameraState::Connecting,
                        state_detail: None,
                        created_at: now,
                        updated_at: now,
                    })
                    .await
                    .map_err(WiringError::Database)?;
                info!(camera = %label, camera_id = %cam_cfg.id, "configured camera registered in database");
            }
            Some(mut row) => {
                row.name = cam_cfg.name.clone();
                row.url = cam_cfg.url.to_string();
                row.transport = transport.to_string();
                repos
                    .cameras
                    .update(&row)
                    .await
                    .map_err(WiringError::Database)?;
            }
        }

        // The registry builds the whole chain — HLS assembler bootstrap +
        // register, `SegmentWritten` listener, ingest per URL scheme, muxer,
        // motion gate, `Recorder`, `CameraSupervisor` on a child token, and
        // the per-camera keyframe broadcaster + CV feed when teed
        // ([server/wiring] runtime lifecycle; one code path shared with the
        // API's camera create and update). Boot failures
        // abort per D3 (fail fast at boot).
        camera_registry.start(cam_cfg).await?;
        info!(camera = %label, camera_id = %cam_cfg.id, "configured camera chain started");
    }

    // Runtime-created cameras survive restarts: any `cameras` row absent from
    // the config file was created through `addCamera` in an earlier run, so
    // rebuild its chain from the row with the pinned runtime defaults
    // ([server/wiring] runtime lifecycle — config remains the source of truth
    // for config-declared cameras).
    let config_ids: std::collections::HashSet<falcon_core::CameraId> =
        config.cameras.values().map(|c| c.id).collect();
    let mut db_camera_offset = 0u32;
    loop {
        let rows = repos
            .cameras
            .list(500, db_camera_offset)
            .await
            .map_err(WiringError::Database)?;
        let page_len = rows.len();
        for row in rows {
            if config_ids.contains(&row.id) {
                continue;
            }
            let cfg = crate::camera_registry::camera_config_from_row(&row)?;
            camera_registry.start(&cfg).await?;
            info!(
                camera_id = %row.id,
                camera = %row.name,
                "runtime-created camera restored from database"
            );
        }
        if page_len < 500 {
            break;
        }
        db_camera_offset += 500;
    }
    Ok(())
}

/// Start the `retention-sweeper` task (with disk-pressure eviction when a
/// disk monitor exists and `storage.disk_evict_enabled`).
pub(super) fn spawn_retention_sweeper(
    config: &FalconConfig,
    storage: &Arc<dyn Storage>,
    repos: &Repositories,
    disk_monitor: &Option<Arc<DiskMonitor>>,
    event_bus: &Arc<dyn EventBus>,
    shutdown: &GracefulShutdown,
) -> JoinHandle<()> {
    // Retention sweeper (adr/0044): one supervised task sweeping every
    // camera row each tick by its effective recording settings, read afresh
    // every sweep (the API override, else the config file's, else
    // keep-forever for a camera added through the API). When
    // `storage.disk_evict_enabled` and a disk monitor exists, the same task
    // also runs the emergency disk-pressure eviction loop (oldest-first,
    // ignoring every setting, `storage:disk` health component).
    let policies = CameraRecordingPolicies::new(
        repos.cameras.clone(),
        config
            .cameras
            .values()
            .map(|c| (c.id, c.recording.clone()))
            .collect(),
    );
    let mut sweeper = RetentionSweeper::new(
        RetentionConfig::new(config.storage.chunk_duration),
        Arc::new(policies),
        storage.clone(),
        repos.chunks.clone(),
        repos.reviews.clone(),
    );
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
    let sweep_cancel = shutdown.child_token();
    spawn_supervised("retention-sweeper", shutdown.clone(), async move {
        sweeper.run(sweep_cancel).await
    })
}

/// Start the `orphan-sweeper` task unless `storage.orphan_sweep_enabled` is
/// off.
pub(super) fn spawn_orphan_sweeper(
    config: &FalconConfig,
    storage: &Arc<dyn Storage>,
    repos: &Repositories,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    // Orphan reconciliation ([stream/retention]): collects storage objects
    // under `cameras/` that no DB row references (crash-mid-put garbage).
    // One pass shortly after boot, then every `storage.orphan_sweep_interval`.
    if config.storage.orphan_sweep_enabled {
        let orphan_sweeper = falcon_record::OrphanSweeper::new(
            falcon_record::OrphanConfig {
                grace: config.storage.orphan_grace,
                sweep_interval: config.storage.orphan_sweep_interval,
                max_delete_per_sweep: config.storage.orphan_max_delete_per_sweep,
            },
            storage.clone(),
            repos.chunks.clone(),
            repos.recordings.clone(),
        );
        let orphan_cancel = shutdown.child_token();
        Some(spawn_supervised(
            "orphan-sweeper",
            shutdown.clone(),
            async move { orphan_sweeper.run(orphan_cancel).await },
        ))
    } else {
        info!("orphan sweep disabled (storage.orphan_sweep_enabled = false)");
        None
    }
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
    spawn_supervised_unit("chunk-sweeper", shutdown.clone(), async move {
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
    })
}
