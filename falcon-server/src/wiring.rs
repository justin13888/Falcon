//! Build the dependency graph and run the server until shutdown.
//!
//! [`run_server`] fixes the order subsystems start and drain in; each
//! subsystem's construction lives in its own `wire_*` module
//! (adr/0029-crate-topology.pkl).

mod wire_alerts;
mod wire_analysis;
mod wire_api;
mod wire_db;
mod wire_models;
mod wire_motion;
mod wire_record;
mod wire_storage;
mod wire_vision;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use falcon_api::{Probes, StartupStep};
use falcon_core::{
    BroadcastEventBus, EventBus, FalconConfig, GracefulShutdown, MetricsHandle, ObservabilityGuard,
    WallClock, await_with_timeout, spawn_supervised_unit,
};
use falcon_db::DbError;
use falcon_live::HlsRegistry;
use falcon_storage::StorageError;
use falcon_vision::SchedulerKeyframe;
use tracing::{instrument, warn};

#[cfg(test)]
pub(crate) use wire_analysis::test_rig;
pub(crate) use wire_analysis::{AnalysisRig, AnalysisSource, chain_analysis};
pub(crate) use wire_motion::{CameraCleanupHooks, MotionGateDirectory, camera_motion};

use crate::signal;

/// Errors raised while assembling the server's runtime dependency graph
/// (storage backends, database). These are honest wiring failures — not the
/// config-file read errors that [`falcon_core::ConfigError::Read`] models.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WiringError {
    #[error("failed to build storage backend: {0}")]
    Storage(#[from] StorageError),
    #[error("failed to initialise database: {0}")]
    Database(#[from] DbError),
    #[error("{0}")]
    PublicOrigin(String),
    #[error(transparent)]
    UnsupportedCameraScheme(#[from] falcon_ingest::UnsupportedCameraScheme),
    #[error("camera {0} already has a running chain")]
    CameraAlreadyRunning(falcon_core::CameraId),
    #[error("camera row carries an unparsable URL `{url}`: {reason}")]
    InvalidCameraUrl { url: String, reason: String },
    #[error(
        "camera {camera} carries an invalid zones_json or masks_json override: {reason}. The \
         API validates zones and masks before writing them, so this row was edited out of \
         band; clear the column or fix it"
    )]
    InvalidCameraZones {
        camera: falcon_core::CameraId,
        reason: String,
    },
}

/// Run the `serve` command end-to-end against `config`. Returns when the
/// graceful shutdown root fires. Each subsystem's construction lives in
/// its `wire_*` module; this function fixes the order they run in.
#[instrument(skip_all)]
pub(crate) async fn run_server(
    config: FalconConfig,
    guard: ObservabilityGuard,
) -> eyre::Result<()> {
    let shutdown = GracefulShutdown::new();
    // Signal handler stops the server on Ctrl-C / SIGTERM. Supervised so that
    // an unexpected early exit (before it trips shutdown itself) still brings
    // the process down rather than leaving it deaf to signals.
    let _signal_handle = spawn_supervised_unit(
        "signal-handler",
        shutdown.clone(),
        signal::install(shutdown.clone()),
    );

    // The probes come first (adr/0017): the heartbeat `/livez` reads, and
    // the ops listener, so `/startupz` reports each step below as it lands
    // and `/readyz` answers 503 until the readiness probe is installed.
    let probes = Probes::new();
    let heartbeat_handle = spawn_supervised_unit(
        "heartbeat",
        shutdown.clone(),
        probes.heartbeat().clone().run(shutdown.child_token()),
    );
    let ops_handle = wire_api::spawn_ops_listener(
        &config,
        MetricsHandle::new(guard.metrics_handle()),
        probes.clone(),
        &shutdown,
    )
    .await?;

    let (pool, repos, pool_metrics_handle) = wire_db::open(&config, &shutdown).await?;
    // With `database.auto_migrate = false` the operator migrates out of band
    // (`falcon migrate`); a connected pool is then as far as boot can tell.
    probes.startup().complete(StartupStep::Migrations);

    // Storage backends. With encryption on, this unwraps the master key.
    let wire_storage::StorageStack { storage, media } =
        wire_storage::build_storage(&config).await?;
    probes.startup().complete(StartupStep::Keys);
    // Chunks a crash left open are reconciled before any recorder starts
    // appending (adr/0036). A failure here is logged, not fatal: recording
    // new footage outranks tidying old, and the next boot retries.
    if let Err(e) =
        falcon_record::recover_open_chunks(&media, repos.chunks.as_ref(), repos.segments.as_ref())
            .await
    {
        tracing::error!(error = %e, "chunk recovery failed; retrying at next boot");
    }
    // Review items a crash or a lost write left open, of every camera,
    // including ones since removed, are closed before analysis starts
    // (adr/0038). Each analyzer also sweeps its own camera as it starts.
    match repos.reviews.close_open(None, None).await {
        Ok(0) => {}
        Ok(closed) => tracing::warn!(closed, "closed review items left open at shutdown"),
        Err(e) => tracing::error!(error = %e, "review item recovery failed; retrying at next boot"),
    }

    // Event bus.
    let event_bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(2_048));

    let health_handle = wire_db::spawn_health_recorder(&event_bus, &repos, &shutdown);
    // Journaled from the bus's first event, before any camera starts, so the
    // event stream can replay everything this process published.
    let (journal_feed, journal_handle) =
        wire_api::spawn_event_journal(&event_bus, &repos, &shutdown);
    let clock = WallClock::shared();
    // The alert engine subscribes before any camera starts, so it sees
    // every review item analysis publishes (adr/0043).
    let wire_alerts::Alerts {
        engine: alert_engine,
        handles: alert_handles,
    } = wire_alerts::spawn_alerts(&event_bus, &repos, &clock, &shutdown)?;

    // HLS registry and per-camera assemblers (bootstrapped from DB).
    let hls_registry = HlsRegistry::new();

    let decoder = wire_vision::keyframe_decoder();
    let wire_models::Models {
        object_detector,
        faces,
        face_matcher,
    } = wire_models::select(&config, &repos).await?;

    // Audio classifier + frame channel ([server/wiring] step 8, matrix row
    // "Audio classifier"): selected ONLY when `audio.enabled = true`. With
    // the default `false`, `build_audio_rig` returns `None` and nothing
    // audio-shaped exists anywhere — no classifier, no channel, no tee on
    // any camera (ingest audio stays off too), and no analyzer task below.
    let audio_rig = wire_models::build_audio_rig(&config.audio).await?;
    probes.startup().complete(StartupStep::Models);

    // Motion-gate keyframe feed: one bounded channel from the per-camera
    // forwarders into the decode pump, created up front so cameras added at
    // runtime can join it ([server/wiring] runtime lifecycle). `None` when
    // no camera gates recording on motion. Detection and faces do not use
    // it: each camera's analyzer has its own feed (adr/0011).
    let cv_active = config.cameras.values().any(|c| c.motion_gating);
    let (cv_tx, cv_rx) = if cv_active {
        let (tx, rx) = tokio::sync::mpsc::channel::<SchedulerKeyframe>(
            wire_vision::CV_KEYFRAME_QUEUE_CAPACITY,
        );
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // Per-camera motion gates, bridged to the CV scheduler's decoded-keyframe
    // feed ([stream/recording] D8): the registry populates it per
    // `motion_gating = true` chain, the scheduler feeds it via
    // `with_motion_sink` below.
    let motion_gates = Arc::new(wire_motion::MotionGateDirectory::default());

    // ONE `HealthSignal` construction point for the CV components
    // (core/event-bus.md `HealthSignal`): the detection scheduler and the
    // audio analyzer share this registry, so overlapping writers of a
    // `cv:camera:{id}` component degrade the same instance under distinct
    // causes, and the `cv:persistence` component is one shared signal
    // across every deferred-write queue (motion-gate pump, analysis, audio),
    // each under its own cause.
    let cv_health = falcon_core::HealthRegistry::new(event_bus.clone());
    // One recording-cursor map for the process: recorders publish their
    // position into it (via the camera registry), the CV scheduler and audio
    // analyzer read from it to stamp events with the footage they came from
    // ([core/recording-cursor], [cv/pipeline] "Event linkage").
    let recording_cursors = falcon_core::RecordingCursors::new();
    let cv_persistence_health = cv_health.component("cv:persistence");

    // The analysis rig (adr/0011): one inference pool over the detector,
    // shared by every camera's analyzer. `None` when detection is off or
    // its model is missing.
    let analysis = match object_detector {
        Some(detector) => Some(Arc::new(wire_analysis::AnalysisRig::new(
            detector,
            wire_analysis::AnalysisRigParts {
                detection: &config.detection,
                repos: &repos,
                event_bus: &event_bus,
                clock: &clock,
                health: &cv_health,
                persistence_health: &cv_persistence_health,
                cursors: &recording_cursors,
                faces: faces.filter(|_| config.face.enabled),
            },
        )?)),
        None => None,
    };

    // Per-camera CV cleanup hooks: the camera registry invokes these on
    // every chain stop/rebuild so the scheduler and analyzer drop their
    // per-camera state ([cv/pipeline] camera removal). Hooks are registered
    // below, after the scheduler / analyzer exist.
    let cv_cleanup = Arc::new(wire_motion::CameraCleanupHooks::default());

    // The runtime camera registry ([server/wiring] runtime lifecycle): boot
    // populates it below; afterwards it is the single mutation point, driven
    // by the API's camera writes through `RegistryCameraLifecycle`.
    let camera_registry =
        crate::camera_registry::CameraRegistry::new(crate::camera_registry::CameraRegistryDeps {
            repos: repos.clone(),
            media: media.clone(),
            chunk_duration: config.storage.chunk_duration,
            event_bus: event_bus.clone(),
            hls_registry: hls_registry.clone(),
            clock: clock.clone(),
            ingest: config.ingest.clone(),
            shutdown: shutdown.clone(),
            cv_keyframes: cv_tx,
            analysis: analysis.clone(),
            motion_gates: motion_gates.clone(),
            // The decoder's codec capability, so every gate can fail open on
            // an un-analyzable stream codec ([stream/recording] D11).
            analysis_capability: wire_motion::analysis_capability_from_decoder(&decoder),
            // Audio tee sender for every camera chain — present iff
            // `audio.enabled`; its presence also switches ingest audio on
            // ([stream/ingest] "Audio demux").
            audio_frames: audio_rig.as_ref().map(|rig| rig.frames_tx.clone()),
            cv_cleanup: cv_cleanup.clone(),
            recording_cursors: recording_cursors.clone(),
        });

    wire_record::start_cameras(&config, &repos, &camera_registry, &clock).await?;

    let disk_monitor = wire_storage::disk_monitor(&config);
    let sweep_handle = wire_record::spawn_retention_sweeper(
        &config,
        &storage,
        &repos,
        &disk_monitor,
        &event_bus,
        &shutdown,
    );
    let orphan_handle = wire_record::spawn_orphan_sweeper(&config, &storage, &repos, &shutdown);
    let chunk_sweep_handle = wire_record::spawn_chunk_sweeper(&media, &repos, &shutdown);

    let cv_shared = wire_vision::CvShared {
        config: &config,
        repos: &repos,
        event_bus: &event_bus,
        clock: &clock,
        shutdown: &shutdown,
        cv_health: &cv_health,
        cv_persistence_health: &cv_persistence_health,
        motion_gates: &motion_gates,
        recording_cursors: &recording_cursors,
        cv_cleanup: &cv_cleanup,
    };
    let cv_handle = wire_vision::spawn_detection_scheduler(
        wire_vision::SchedulerParts { cv_rx, decoder },
        &cv_shared,
    );
    let audio_handle = wire_vision::spawn_audio_analyzer(audio_rig, &cv_shared);
    let analysis_flush_handle = analysis.as_ref().map(|analysis| {
        let forget = analysis.clone();
        cv_cleanup.register(move |camera_id| forget.forget(camera_id));
        falcon_core::spawn_supervised_unit(
            "analysis-deferred-writes",
            shutdown.clone(),
            analysis.deferred_flusher(shutdown.child_token()),
        )
    });
    wire_vision::register_health_cleanup(&cv_health, &cv_cleanup);
    let refresh_handle = wire_vision::spawn_face_refresh(&face_matcher, &shutdown);
    let disk_handle = wire_storage::spawn_disk_monitor(&disk_monitor, &shutdown);
    let (exports, export_handle) = wire_api::spawn_export_queue(&media, &repos, &shutdown);

    let router = wire_api::build_router(wire_api::RouterParts {
        config: &config,
        probes: &probes,
        repos,
        storage: &storage,
        hls_registry: &hls_registry,
        face_matcher,
        camera_registry: &camera_registry,
        journal_feed,
        exports,
        alerts: alert_engine,
        shutdown: &shutdown,
    })
    .await?;

    wire_api::serve(&config, router, &shutdown).await?;

    // Drain the supervised long-running tasks with a bounded deadline
    // ([core/shutdown] `await_with_timeout`): after the root token has fired,
    // wait up to 30s for the camera chains (drained out of the runtime
    // registry — their child tokens are already cancelled), retention
    // sweeper, CV scheduler, and face-matcher refresh to unwind. Stragglers are
    // reported, not
    // aborted — the container runtime's SIGKILL is the hard deadline.
    let mut handles = camera_registry.drain_handles().await;
    handles.push(sweep_handle);
    handles.push(chunk_sweep_handle);
    if let Some(orphan_handle) = orphan_handle {
        handles.push(orphan_handle);
    }
    if let Some(cv_handle) = cv_handle {
        handles.push(cv_handle);
    }
    if let Some(audio_handle) = audio_handle {
        handles.push(audio_handle);
    }
    if let Some(analysis_flush_handle) = analysis_flush_handle {
        handles.push(analysis_flush_handle);
    }
    handles.push(refresh_handle);
    handles.push(ops_handle);
    handles.push(heartbeat_handle);
    if let Some(disk_handle) = disk_handle {
        handles.push(disk_handle);
    }
    handles.push(pool_metrics_handle);
    handles.push(health_handle);
    handles.push(journal_handle);
    handles.push(export_handle);
    handles.extend(alert_handles);
    let pending = await_with_timeout(handles, std::time::Duration::from_secs(30)).await;
    if pending > 0 {
        warn!(
            pending,
            "some supervised tasks did not drain before the deadline"
        );
    }

    // Checkpoint the WAL and close the pool *after* the drain
    // ([db/repositories] D9): every writer is gone by here, so the
    // `TRUNCATE` checkpoint takes the writer lock uncontended and the next
    // boot's `quick_check` reads the main database file alone. Best-effort —
    // `Pool::shutdown` logs and counts a failure rather than propagating it,
    // because every committed transaction is already in the WAL, which a
    // clean exit keeps under `synchronous=NORMAL` (adr/0036), and a
    // shutdown must not fail on tidying.
    pool.shutdown(config.database.checkpoint_on_shutdown).await;

    drop(guard);
    Ok(())
}
