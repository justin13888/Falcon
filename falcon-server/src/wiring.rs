//! Build the dependency graph and run the server until shutdown.
//!
//! [`run_server`] fixes the order subsystems start and drain in; each
//! subsystem's construction lives in its own `wire_*` module
//! (adr/0029-crate-topology.pkl), and what the runtime settings shape is
//! one [`generation`] (adr/0046).

mod generation;
mod reload;
mod wire_alerts;
mod wire_analysis;
mod wire_api;
mod wire_db;
mod wire_describe;
mod wire_models;
mod wire_motion;
mod wire_record;
mod wire_storage;
mod wire_vision;

#[cfg(test)]
mod gating_tests;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use falcon_api::{Probes, StartupStep};
use falcon_core::{
    BroadcastEventBus, CameraStats, EventBus, FalconConfig, GracefulShutdown, HealthSignal,
    MetricsHandle, ObservabilityGuard, RuntimeSettings, WallClock, await_with_timeout,
    spawn_supervised,
};
use falcon_db::DbError;
use falcon_live::HlsRegistry;
use falcon_storage::StorageError;
use tracing::{instrument, warn};

#[cfg(test)]
pub(crate) use wire_analysis::test_rig;
pub(crate) use wire_analysis::{AnalysisRig, AnalysisSource, analysis_source};
pub(crate) use wire_motion::{CameraCleanupHooks, MotionGateDirectory, camera_motion};
#[cfg(test)]
pub(crate) use wire_storage::{build_storage, spawn_replicators};

use crate::signal;

/// Decrypted recorded footage held in memory for its next viewer, for all
/// cameras together: a minute of one 8 Mbit/s camera, several of a substream.
const FRAGMENT_CACHE_BYTES: usize = 64 * 1024 * 1024;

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
}

/// What the serve loop does next.
enum Next {
    Stop,
    Reload {
        settings: Box<RuntimeSettings>,
        /// The API writer waiting for the outcome; `None` for a change the
        /// poll found (an import, another replica).
        reply: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    },
}

/// Run the `serve` command end-to-end against the bootstrap `config`.
/// Returns when the graceful shutdown root fires.
///
/// The process's lasting handles are built once: the probes and ops
/// listener, the database, storage and keys, the event bus, journal, alert
/// engine and sweepers, the credential resolver, and the main listener.
/// Everything the runtime settings shape is built per generation
/// ([`generation::Generation`]): a settings change rebuilds it in-process
/// while the listener answers 503 (adr/0046).
#[instrument(skip_all)]
pub(crate) async fn run_server(
    config: FalconConfig,
    guard: ObservabilityGuard,
) -> eyre::Result<()> {
    let shutdown = GracefulShutdown::new();
    // Signal handler stops the server on Ctrl-C / SIGTERM. Supervised so that
    // an unexpected early exit (before it trips shutdown itself) reinstalls
    // it rather than leaving the process deaf to signals.
    let _signal_handle = spawn_supervised("signal-handler", shutdown.clone(), {
        let shutdown = shutdown.clone();
        move || signal::install(shutdown.clone())
    });

    // The probes come first (adr/0076): the heartbeat `/livez` reads, and
    // the ops listener, so `/startupz` reports each step below as it lands
    // and `/readyz` answers 503 until the readiness probe is installed.
    let probes = Probes::new();
    let heartbeat_handle = spawn_supervised("heartbeat", shutdown.clone(), {
        let (heartbeat, cancel) = (probes.heartbeat().clone(), shutdown.child_token());
        move || heartbeat.clone().run(cancel.clone())
    });
    let ops_handle = wire_api::spawn_ops_listener(
        &config,
        MetricsHandle::new(guard.metrics_handle()),
        probes.clone(),
        &shutdown,
    )
    .await?;

    let wire_db::Database {
        pool,
        repos,
        cluster,
        metrics_handle: pool_metrics_handle,
        instance_lock,
    } = wire_db::open(&config, &shutdown).await?;
    // With `database.auto_migrate = false` the operator migrates out of band
    // (`falcon migrate`); a connected pool is then as far as boot can tell.
    probes.startup().complete(StartupStep::Migrations);

    // Storage backends. With encryption on, this reads the master key and
    // checks it wraps every stored data key (adr/0051).
    let wire_storage::StorageStack {
        storage,
        media,
        sealer,
        envelope,
        replicas,
    } = wire_storage::build_storage(&config, &repos).await?;
    probes.startup().complete(StartupStep::Keys);
    let stores = media.identities().clone();
    // Chunks a crash left open are reconciled before any recorder starts
    // appending (adr/0036). A failure here is logged, not fatal: recording
    // new footage outranks tidying old, and the next boot retries.
    if let Err(e) =
        falcon_record::recover_open_chunks(&media, repos.chunks.as_ref(), repos.segments.as_ref())
            .await
    {
        tracing::error!(error = %e, "chunk recovery failed; retrying at next boot");
    }
    // Review items a crash or a lost write left open, of every camera no
    // other server records, including ones since removed, are closed before
    // analysis starts (adr/0038, adr/0075). Each analyzer also sweeps its
    // own camera as it starts.
    match repos.reviews.close_unowned().await {
        Ok(0) => {}
        Ok(closed) => tracing::warn!(closed, "closed review items left open at shutdown"),
        Err(e) => tracing::error!(error = %e, "review item recovery failed; retrying at next boot"),
    }

    let event_bus: Arc<dyn EventBus> = Arc::new(BroadcastEventBus::new(2_048));
    let health_handle = wire_db::spawn_health_recorder(&event_bus, &repos, &shutdown);
    // Journaled from the bus's first event, before any camera starts, so the
    // event stream can replay everything this process published.
    let (journal_feed, journal_handle) =
        wire_api::spawn_event_journal(&event_bus, &repos, &shutdown);
    let tail_handle = wire_api::spawn_journal_tail(&cluster, &journal_feed, &repos, &shutdown);
    let clock = WallClock::shared();
    // What each running camera is doing, and whether its footage is written.
    // They outlast a generation, so a settings change neither ends a fault
    // nor hides one (adr/0072).
    let camera_stats = CameraStats::new();
    let storage_writes = Arc::new(HealthSignal::new("storage:writes", event_bus.clone()));
    // The alert workers subscribe before any camera or sweeper starts, so
    // they hear every review item and storage fault (adr/0072).
    let wire_alerts::Alerts {
        engine: alert_engine,
        handles: alert_handles,
    } = wire_alerts::spawn_alerts(
        &event_bus,
        &repos,
        &clock,
        Arc::new(camera_stats.clone()),
        &shutdown,
    )?;
    let hls_registry = HlsRegistry::new(FRAGMENT_CACHE_BYTES);

    let disk_monitor = wire_storage::disk_monitor(&config);
    let sweep_handle = wire_record::spawn_retention_sweeper(
        &config,
        &storage,
        &stores,
        &repos,
        &disk_monitor,
        &event_bus,
        &cluster,
        &shutdown,
    );
    let orphan_handle =
        wire_record::spawn_orphan_sweeper(&config, &storage, &stores, &repos, &shutdown);
    let chunk_sweep_handle = wire_record::spawn_chunk_sweeper(&media, &repos, &shutdown);
    let store_handle = wire_storage::spawn_store_monitor(&stores, &event_bus, &shutdown);
    let disk_handle = wire_storage::spawn_disk_monitor(&disk_monitor, &shutdown);
    let replication_handles =
        wire_storage::spawn_replicators(replicas, &media, &repos, &event_bus, &clock, &shutdown);
    // Stored like footage, so each snapshot replicates like it (adr/0063).
    let snapshot_handle = crate::backup::spawn_snapshotter(
        &config,
        &pool,
        media.storage(),
        &repos,
        &event_bus,
        &clock,
        &shutdown,
    );
    // Today's, tomorrow's and the next day's data keys, made ahead so a
    // database backup taken at any time of a day holds the keys of the
    // day after it (adr/0052). Only with encryption on.
    let key_handle =
        crate::keys::spawn_provisioner(envelope, repos.cameras.clone(), clock.clone(), &shutdown);
    let (exports, export_handle) = wire_api::spawn_export_queue(&media, &repos, &shutdown);
    let exports: Arc<dyn falcon_core::ClipExporter> = exports;
    let alert_engine: Arc<dyn falcon_core::AlertNotifier> = alert_engine;

    #[cfg(not(feature = "dev-noauth"))]
    if !config.auth.enabled {
        eyre::bail!(
            "auth.enabled = false but the `dev-noauth` feature is not compiled in. \
             Refusing to start without auth."
        );
    }
    let authn =
        wire_api::authenticator(&config.auth, &config.server, &sealer, repos.clone()).await?;
    wire_api::announce_setup(&authn).await;

    let (reloads, mut reload_rx) = tokio::sync::mpsc::channel::<generation::Reload>(1);
    let lasting = generation::Lasting {
        config: &config,
        probes: &probes,
        repos: &repos,
        storage: &storage,
        media: &media,
        sealer: &sealer,
        event_bus: &event_bus,
        clock: &clock,
        hls_registry: &hls_registry,
        authn: &authn,
        journal_feed: &journal_feed,
        exports: &exports,
        alerts: &alert_engine,
        disk_monitor: &disk_monitor,
        camera_stats: &camera_stats,
        storage_writes: &storage_writes,
        cluster: &cluster,
        reloads: &reloads,
        shutdown: &shutdown,
    };

    // The first generation runs the stored settings, or the defaults when
    // they no longer start ([`reload::SettingsRuntime::boot`]).
    let settings_health = HealthSignal::new("settings", event_bus.clone());
    let mut runtime =
        reload::SettingsRuntime::boot(lasting, repos.settings.clone(), settings_health).await?;
    probes.startup().complete(StartupStep::Models);
    // Only now that it can record does this server ask for cameras, so none
    // is taken from another server to wait for this one to boot (adr/0075).
    let leaving = tokio_util::sync::CancellationToken::new();
    let cluster_handles =
        wire_db::spawn_cluster(&cluster, &pool, &event_bus, &shutdown, leaving.clone());

    let slot = wire_api::RouterSlot::default();
    slot.set(
        runtime
            .running()
            .map(|generation| generation.router.clone()),
    );
    let main_handle = wire_api::serve(&config, &slot, &shutdown).await?;

    let mut poll = tokio::time::interval(crate::reconciler::RECONCILE_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    poll.tick().await;
    while let Some(running) = runtime.running() {
        let scope = running.scope.clone();
        let next = tokio::select! {
            () = shutdown.wait() => Next::Stop,
            () = scope.wait() => {
                // Supervised tasks restart rather than fire their scope
                // (adr/0054), so nothing but a reload, handled below, fires a
                // running generation's scope; one that fires anyway leaves no
                // generation to serve from, and the process goes down.
                tracing::error!("the runtime generation stopped on its own; shutting down");
                shutdown.trigger();
                Next::Stop
            }
            Some(generation::Reload { settings, reply }) = reload_rx.recv() => {
                Next::Reload { settings: Box::new(settings), reply: Some(reply) }
            }
            _ = poll.tick() => match runtime.poll().await {
                Some(settings) => Next::Reload { settings: Box::new(settings), reply: None },
                None => continue,
            },
        };
        match next {
            Next::Stop => break,
            // A write the poll already applied, or one that changes nothing.
            Next::Reload {
                settings: next,
                reply,
            } if *next == *runtime.settings() => {
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
            }
            Next::Reload {
                settings: next,
                reply,
            } => {
                slot.set(None);
                let outcome = match runtime.reload(*next).await {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        if let Some(reply) = reply {
                            let _ = reply.send(Err(e.to_string()));
                        }
                        shutdown.trigger();
                        break;
                    }
                };
                slot.set(
                    runtime
                        .running()
                        .map(|generation| generation.router.clone()),
                );
                // The writer may have given up waiting; the outcome stands.
                if let Some(reply) = reply {
                    let _ = reply.send(outcome);
                }
            }
        }
    }
    // A request that arrives while the root drains gets the 503 too.
    slot.set(None);
    drop(reload_rx);

    // Drain the supervised long-running tasks with a bounded deadline
    // ([core/shutdown] `await_with_timeout`): wait up to 30s for the
    // generation's cameras and analysis, the sweepers and the listeners to
    // unwind. Stragglers are reported, not aborted — the container
    // runtime's SIGKILL is the hard deadline.
    let mut handles = match runtime.into_running() {
        Some(generation) => generation.stop().await,
        None => Vec::new(),
    };
    // Every camera has stopped, so another server may take them at once.
    leaving.cancel();
    handles.extend(cluster_handles);
    handles.extend(tail_handle);
    handles.push(main_handle);
    handles.push(sweep_handle);
    handles.push(chunk_sweep_handle);
    handles.extend(orphan_handle);
    handles.push(ops_handle);
    handles.push(heartbeat_handle);
    handles.extend(disk_handle);
    handles.extend(store_handle);
    handles.extend(replication_handles);
    handles.extend(snapshot_handle);
    handles.extend(key_handle);
    handles.push(pool_metrics_handle);
    handles.push(health_handle);
    handles.push(journal_handle);
    handles.push(export_handle);
    handles.extend(alert_handles);
    let pending = await_with_timeout(handles, DRAIN_TIMEOUT).await;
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

    drop(instance_lock);
    drop(guard);
    Ok(())
}

/// How long a drain waits for tasks to finish.
const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait a bounded time for a stopped generation's tasks. One that does
/// not finish is reported and left running out its cancellation.
async fn drain(handles: Vec<tokio::task::JoinHandle<()>>) {
    let left = await_with_timeout(handles, DRAIN_TIMEOUT).await;
    if left > 0 {
        warn!(left, "some tasks of the previous generation did not drain");
    }
}
