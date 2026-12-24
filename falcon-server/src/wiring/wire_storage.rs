//! Storage wiring: the backend stack, the stores' identity checks
//! (adr/0061), off-site replication (adr/0063) and the disk monitor.

use std::path::Path;
use std::sync::Arc;

use falcon_api::StorageDisks;
use falcon_core::{
    Clock, EventBus, FalconConfig, GracefulShutdown, HealthSignal, StorageBackendConfig,
    spawn_supervised,
};
use falcon_db::Repositories;
use falcon_record::{DbOutbox, ReplicaTarget, Replicator};
use falcon_storage::{
    ChunkStore, CredentialSealer, DiskMonitor, DiskPressure, EncryptedStorage, Envelope,
    GuardedStorage, RedundantStorage, Spool, Storage, StorageError, StoreIdentities, StoreRole,
    StoreStatus,
};
use jiff::Timestamp;
use tokio::task::JoinHandle;

use super::WiringError;

/// Interval between disk free-space samples for the `disk-monitor` task
/// ([storage/interface] disk monitoring). Frequent enough to catch a filling
/// disk well before the retention sweep cadence matters; cheap (one statvfs
/// per filesystem root).
const DISK_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Interval between identity checks of every store: how long a volume
/// unmounted under a running server can go unnoticed (adr/0061).
const STORE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// The storage stack, seen two ways.
pub(crate) struct StorageStack {
    /// Whole objects (`/readyz`, retention and orphan deletes and
    /// listings), sealed whole when encryption is on.
    pub storage: Arc<dyn Storage>,
    /// Chunks and init segments: what recorders write and HLS reads
    /// (adr/0008). Over the same backend, sealing per fragment.
    pub media: Arc<ChunkStore>,
    /// Seals camera credentials through the envelope (adr/0046, adr/0051),
    /// whether or not footage is encrypted. Built without reading the key:
    /// a deployment without one runs anonymous cameras only.
    pub sealer: CredentialSealer,
    /// The envelope footage is sealed through, when encryption is on: the
    /// key provisioner makes its data keys a day ahead.
    pub envelope: Option<Arc<Envelope>>,
    /// The off-site stores [`spawn_replicators`] keeps up to date.
    pub replicas: Vec<ReplicaTarget>,
}

pub(crate) async fn build_storage(
    config: &FalconConfig,
    repos: &Repositories,
) -> Result<StorageStack, WiringError> {
    let mut identities = Vec::new();
    // Each backend behind its own identity, so a refused store fails its
    // writes alone and the redundant fan-out goes on to the next.
    let mut guarded =
        |role, cfg: &StorageBackendConfig| -> Result<Arc<dyn Storage>, StorageError> {
            let backend = crate::store::backend(config, cfg)?;
            Ok(
                match crate::store::identity(config, cfg, role, &backend, repos)? {
                    Some(identity) => {
                        identities.push(identity.clone());
                        Arc::new(GuardedStorage::new(identity))
                    }
                    None => backend,
                },
            )
        };
    let primary = guarded(StoreRole::Primary, &config.storage.primary)?;
    let mut fallbacks = Vec::new();
    for cfg in &config.storage.fallbacks {
        fallbacks.push(guarded(StoreRole::Fallback, cfg)?);
    }
    let mut replicas = Vec::new();
    for cfg in &config.storage.replicas {
        replicas.push(ReplicaTarget {
            location: crate::backup::location(cfg)?,
            storage: guarded(StoreRole::Replica, cfg)?,
        });
    }
    // Before anything is stored, so no write is owed to an old set of
    // targets (adr/0063). A replica no longer configured is owed nothing.
    let targets: Vec<String> = replicas.iter().map(|r| r.location.clone()).collect();
    repos
        .replication
        .set_targets(&targets, Timestamp::now())
        .await?;
    let identities = StoreIdentities::new(identities);
    // A refused store is reported and refuses writes; it does not stop the
    // server, which may record to the others (adr/0061).
    identities.check_all().await;
    let base: Arc<dyn Storage> = if fallbacks.is_empty() && replicas.is_empty() {
        primary
    } else {
        let base = RedundantStorage::new(primary, fallbacks, config.storage.fallback_budget);
        Arc::new(if replicas.is_empty() {
            base
        } else {
            base.with_outbox(Arc::new(DbOutbox::new(repos.replication.clone())))
        })
    };
    let media = ChunkStore::new(base.clone(), spool(config)).with_identities(identities);
    // One envelope, so footage and credentials share the master key read
    // and the data key cache.
    let envelope = crate::keys::envelope(config, repos);
    let sealer = CredentialSealer::new(envelope.clone());
    if config.storage.encryption.enabled {
        // Read the master key once at boot, so an unreadable or malformed
        // key fails startup instead of the first recording, and `/startupz`
        // can report the key ready (adr/0076). A key that does not wrap
        // the stored data keys (replaced without `falcon keys rotate`)
        // fails startup too, rather than every read of old footage.
        envelope.check_key().await.map_err(StorageError::from)?;
        envelope.check_store().await.map_err(StorageError::from)?;
        Ok(StorageStack {
            storage: Arc::new(EncryptedStorage::new(base, envelope.clone())),
            media: Arc::new(media.with_encryption(envelope.clone())),
            sealer,
            envelope: Some(envelope),
            replicas,
        })
    } else {
        Ok(StorageStack {
            storage: base,
            media: Arc::new(media),
            sealer,
            envelope: None,
            replicas,
        })
    }
}

/// Where open chunks accumulate: `storage.spool_dir`, or memory when the
/// primary backend is memory too (nothing of it survives a restart, so
/// neither need the spool).
fn spool(config: &FalconConfig) -> Spool {
    match config.storage.primary {
        StorageBackendConfig::Memory => Spool::memory(),
        _ => Spool::dir(config.storage.spool_dir.clone()),
    }
}

/// Start the `store-identity` task: every [`STORE_CHECK_INTERVAL`] it checks
/// each store and keeps the `storage:identity` health component in step.
/// None without a persistent store.
pub(super) fn spawn_store_monitor(
    stores: &StoreIdentities,
    event_bus: &Arc<dyn EventBus>,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    stores.iter().next()?;
    let stores = stores.clone();
    let health = Arc::new(HealthSignal::new("storage:identity", event_bus.clone()));
    let cancel = shutdown.child_token();
    let handle = spawn_supervised("store-identity", shutdown.clone(), move || {
        let (stores, health, cancel) = (stores.clone(), health.clone(), cancel.clone());
        async move {
            let mut interval = tokio::time::interval(STORE_CHECK_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    _ = interval.tick() => {
                        stores.check_all().await;
                        report_stores(&stores, &health);
                    }
                }
            }
        }
    });
    Some(handle)
}

/// Start one `replicator` task per off-site target (adr/0063), copying what
/// it is owed from the raw stack below `media`. Each is a cause of its own on
/// the `storage:replication` health component.
pub(crate) fn spawn_replicators(
    replicas: Vec<ReplicaTarget>,
    media: &ChunkStore,
    repos: &Repositories,
    event_bus: &Arc<dyn EventBus>,
    clock: &Arc<dyn Clock>,
    shutdown: &GracefulShutdown,
) -> Vec<JoinHandle<()>> {
    let health = Arc::new(HealthSignal::new("storage:replication", event_bus.clone()));
    let spawn = |target| {
        let replicator = Arc::new(Replicator::new(
            target,
            media.storage().clone(),
            media.identities().clone(),
            repos.replication.clone(),
            health.clone(),
            clock.clone(),
        ));
        let cancel = shutdown.child_token();
        spawn_supervised("replicator", shutdown.clone(), move || {
            let (replicator, cancel) = (replicator.clone(), cancel.clone());
            async move { replicator.run(cancel).await }
        })
    };
    replicas.into_iter().map(spawn).collect()
}

/// Degrade `health` for each refused store, and recover it for each
/// verified one.
fn report_stores(stores: &StoreIdentities, health: &HealthSignal) {
    for store in stores.iter() {
        let location = store.location();
        match store.status() {
            StoreStatus::Refused(cause) => {
                health.degrade_cause(location, format!("store {location} is refused: {cause}"));
            }
            StoreStatus::Verified => {
                health.recover_cause(location, format!("store {location} is verified"));
            }
            StoreStatus::Unchecked | StoreStatus::Unreachable(_) => {}
        }
    }
}

/// The disk monitor over every filesystem backend root, if any exists.
pub(super) fn disk_monitor(config: &FalconConfig) -> Option<Arc<DiskMonitor>> {
    // Disk monitor over every filesystem backend root ([storage/interface]):
    // publishes the disk gauges and drives the retention sweeper's eviction
    // from the primary's ([`primary_pressure`]). It never feeds `/readyz`
    // (adr/0076). Only built when a filesystem backend exists — S3/memory
    // have no local medium to watch.
    let fs_roots: Vec<std::path::PathBuf> = std::iter::once(&config.storage.primary)
        .chain(config.storage.fallbacks.iter())
        .chain(config.storage.replicas.iter())
        .filter_map(|backend| match backend {
            StorageBackendConfig::Filesystem { root } => Some(root.clone()),
            _ => None,
        })
        .collect();
    (!fs_roots.is_empty()).then(|| {
        Arc::new(DiskMonitor::new(
            fs_roots,
            config.storage.disk_min_free_bytes,
        ))
    })
}

/// Where the primary backend, the one footage is written to, stores it on a
/// disk.
fn primary_root(config: &FalconConfig) -> Option<&Path> {
    match &config.storage.primary {
        StorageBackendConfig::Filesystem { root } => Some(root),
        _ => None,
    }
}

/// The disk eviction keeps room on: the primary's. Footage deleted for a
/// full fallback need not be there, and the original is not given up for a
/// replica's copy (adr/0066).
pub(super) fn primary_pressure(
    config: &FalconConfig,
    disk_monitor: &Option<Arc<DiskMonitor>>,
) -> Option<Arc<dyn DiskPressure>> {
    disk_monitor.as_ref()?.pressure(primary_root(config)?)
}

/// The monitored disks as the health API reads them (adr/0067): footage is
/// written to the primary backend, so that is the one whose filling is
/// forecast.
pub(super) fn storage_disks(
    config: &FalconConfig,
    disk_monitor: &Option<Arc<DiskMonitor>>,
) -> Option<StorageDisks> {
    let monitor = disk_monitor.clone()?;
    let primary = primary_root(config).map(Path::to_path_buf);
    Some(StorageDisks { monitor, primary })
}

/// Start the `disk-monitor` sampling task for `disk_monitor`, if any.
pub(super) fn spawn_disk_monitor(
    disk_monitor: &Option<Arc<DiskMonitor>>,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    // The sampling task for the disk monitor built above.
    disk_monitor.clone().map(|monitor| {
        let cancel = shutdown.child_token();
        spawn_supervised("disk-monitor", shutdown.clone(), move || {
            let (monitor, cancel) = (monitor.clone(), cancel.clone());
            async move {
                let mut interval = tokio::time::interval(DISK_SAMPLE_INTERVAL);
                // Skip the immediate first tick: construction already sampled.
                interval.tick().await;
                loop {
                    tokio::select! {
                        () = cancel.cancelled() => break,
                        _ = interval.tick() => {
                            // statvfs is a blocking syscall, and a dying disk
                            // is exactly when it may stall — keep it off the
                            // async workers.
                            let monitor = monitor.clone();
                            let _ = tokio::task::spawn_blocking(move || monitor.sample()).await;
                        }
                    }
                }
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// adr/0067: the forecast disk is the primary backend's, never a
    /// replica's, and object storage alone has no disk at all.
    #[test]
    fn the_forecast_disk_is_the_primary_backends() {
        let replica = StorageBackendConfig::Filesystem {
            root: "/tmp/falcon-replica".into(),
        };
        let primary = StorageBackendConfig::Filesystem {
            root: "/tmp/falcon-primary".into(),
        };
        let disks = |primary, replicas| {
            let mut config = FalconConfig::default();
            config.storage.primary = primary;
            config.storage.fallbacks = Vec::new();
            config.storage.replicas = replicas;
            storage_disks(&config, &disk_monitor(&config)).map(|d| d.primary)
        };
        assert_eq!(
            disks(primary, vec![replica.clone()]),
            Some(Some("/tmp/falcon-primary".into()))
        );
        assert_eq!(
            disks(StorageBackendConfig::Memory, vec![replica]),
            Some(None)
        );
        assert_eq!(disks(StorageBackendConfig::Memory, Vec::new()), None);
    }
}
