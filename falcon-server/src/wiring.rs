//! Build the dependency graph and run the server until shutdown.
//!
//! [`run_server`] fixes the order subsystems start and drain in; each
//! subsystem's construction lives in its own `wire_*` module
//! (adr/0029-crate-topology.pkl), and what the runtime settings shape is
//! one [`generation`] (adr/0046).

mod generation;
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
    RuntimeSettings, WallClock, await_with_timeout, spawn_supervised_unit,
};
use falcon_db::DbError;
use falcon_live::HlsRegistry;
use falcon_storage::StorageError;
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
}

/// The settings the first generation runs: the stored document, or the
/// defaults before the first save, with its revision.
async fn stored_settings(
    repos: &falcon_db::Repositories,
) -> eyre::Result<falcon_db::StoredSettings> {
    repos
        .settings
        .get()
        .await
        .map_err(|e| eyre::eyre!("could not read the runtime settings: {e}"))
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
    let wire_storage::StorageStack {
        storage,
        media,
        sealer,
    } = wire_storage::build_storage(&config).await?;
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
    let hls_registry = HlsRegistry::new();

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
    let disk_handle = wire_storage::spawn_disk_monitor(&disk_monitor, &shutdown);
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
    let authn = wire_api::authenticator(&config.auth, &config.server, repos.clone()).await?;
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
        reloads: &reloads,
        shutdown: &shutdown,
    };

    // The first generation runs the stored settings. Settings that no
    // longer start (a model file since removed) fall back to the defaults,
    // with the `settings` health component degraded, so the API stays up
    // to fix them.
    let settings_health = falcon_core::HealthSignal::new("settings", event_bus.clone());
    let stored = stored_settings(&repos).await?;
    // The stored revision the running settings were last compared with:
    // the poll reloads only when it moves on to different settings.
    let mut seen_revision = stored.revision;
    let mut settings = stored.settings;
    let first = match generation::Generation::start(&lasting, &settings).await {
        Ok(generation) => generation,
        Err(e) if settings != RuntimeSettings::default() => {
            tracing::error!(error = %e, "the stored settings do not start; running the defaults");
            settings_health.degrade(format!(
                "the stored settings do not start ({e}); running the defaults until they are \
                 saved again through PUT /api/settings"
            ));
            settings = RuntimeSettings::default();
            generation::Generation::start(&lasting, &settings).await?
        }
        Err(e) => return Err(e),
    };
    probes.startup().complete(StartupStep::Models);

    let slot = wire_api::RouterSlot::default();
    slot.set(Some(first.router.clone()));
    let main_handle = wire_api::serve(&config, &slot, &shutdown).await?;

    let mut current = Some(first);
    let mut poll = tokio::time::interval(crate::reconciler::RECONCILE_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    poll.tick().await;
    while let Some(running) = &current {
        let scope = running.scope.clone();
        let next = tokio::select! {
            () = shutdown.wait() => Next::Stop,
            () = scope.wait() => {
                // A generation's scope fires on its own only when one of its
                // supervised tasks failed: the process goes down, as it
                // would for any other task ([core/shutdown] D1).
                tracing::error!("a runtime task failed; shutting down");
                shutdown.trigger();
                Next::Stop
            }
            Some(generation::Reload { settings, reply }) = reload_rx.recv() => {
                Next::Reload { settings: Box::new(settings), reply: Some(reply) }
            }
            _ = poll.tick() => match repos.settings.get().await {
                Ok(stored) if stored.revision != seen_revision => {
                    seen_revision = stored.revision;
                    if stored.settings == settings {
                        continue;
                    }
                    tracing::info!(revision = stored.revision, "the stored settings changed");
                    Next::Reload { settings: Box::new(stored.settings), reply: None }
                }
                Ok(_) => continue,
                Err(e) => {
                    warn!(error = %e, "could not read the runtime settings; retrying");
                    continue;
                }
            },
        };
        match next {
            Next::Stop => break,
            // A write the poll already applied, or one that changes nothing.
            Next::Reload {
                settings: next,
                reply,
            } if *next == settings => {
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(()));
                }
            }
            Next::Reload {
                settings: next,
                reply,
            } => {
                slot.set(None);
                if let Some(stopped) = current.take() {
                    drain(stopped.stop().await).await;
                }
                let outcome = match generation::Generation::start(&lasting, &next).await {
                    Ok(generation) => {
                        current = Some(generation);
                        settings = *next;
                        settings_health.recover("the saved settings run");
                        tracing::info!("runtime rebuilt on the new settings");
                        Ok(())
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "the new settings do not start; restoring the previous");
                        match generation::Generation::start(&lasting, &settings).await {
                            Ok(generation) => current = Some(generation),
                            Err(again) => {
                                tracing::error!(error = %again, "the previous settings no longer start");
                                if let Some(reply) = reply {
                                    let _ = reply.send(Err(e.to_string()));
                                }
                                shutdown.trigger();
                                break;
                            }
                        }
                        settings_health.degrade(format!(
                            "saved settings do not start ({e}); the previous settings run"
                        ));
                        Err(e.to_string())
                    }
                };
                slot.set(current.as_ref().map(|generation| generation.router.clone()));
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
    let mut handles = match current {
        Some(generation) => generation.stop().await,
        None => Vec::new(),
    };
    handles.push(main_handle);
    handles.push(sweep_handle);
    handles.push(chunk_sweep_handle);
    handles.extend(orphan_handle);
    handles.push(ops_handle);
    handles.push(heartbeat_handle);
    handles.extend(disk_handle);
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
