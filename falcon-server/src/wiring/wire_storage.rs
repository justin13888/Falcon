//! Storage wiring: the backend stack and the disk monitor.

use std::sync::Arc;

use falcon_api::StorageDisks;
use falcon_core::{FalconConfig, GracefulShutdown, StorageBackendConfig, spawn_supervised};
use falcon_db::Repositories;
use falcon_storage::{
    ChunkStore, CredentialSealer, DiskMonitor, EncryptedStorage, Envelope, OpendalStorage,
    RedundantStorage, Spool, Storage, StorageError,
};
use tokio::task::JoinHandle;

use super::WiringError;

/// Interval between disk free-space samples for the `disk-monitor` task
/// ([storage/interface] disk monitoring). Frequent enough to catch a filling
/// disk well before the retention sweep cadence matters; cheap (one statvfs
/// per filesystem root).
const DISK_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

type SecretResolver = Box<dyn Fn(&str) -> Option<String>>;

/// The storage stack, seen two ways.
pub(super) struct StorageStack {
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
}

pub(super) async fn build_storage(
    config: &FalconConfig,
    repos: &Repositories,
) -> Result<StorageStack, WiringError> {
    let resolver: SecretResolver = Box::new(|name: &str| std::env::var(name).ok());
    let fsync = config.storage.fsync_on_write;
    let primary = OpendalStorage::from_config(&config.storage.primary, resolver.as_ref(), fsync)?;
    let mut fallbacks: Vec<Arc<dyn Storage>> = Vec::new();
    for cfg in &config.storage.fallbacks {
        fallbacks.push(Arc::new(OpendalStorage::from_config(
            cfg,
            resolver.as_ref(),
            fsync,
        )?));
    }
    let mut replicas: Vec<Arc<dyn Storage>> = Vec::new();
    for cfg in &config.storage.replicas {
        replicas.push(Arc::new(OpendalStorage::from_config(
            cfg,
            resolver.as_ref(),
            fsync,
        )?));
    }
    let base: Arc<dyn Storage> = if fallbacks.is_empty() && replicas.is_empty() {
        Arc::new(primary)
    } else {
        Arc::new(RedundantStorage::new(
            Arc::new(primary) as Arc<dyn Storage>,
            fallbacks,
            replicas,
            config.storage.fallback_budget,
        ))
    };
    let media = ChunkStore::new(base.clone(), spool(config));
    // One envelope, so footage and credentials share the master key read
    // and the data key cache.
    let envelope = crate::keys::envelope(config, repos);
    let sealer = CredentialSealer::new(envelope.clone());
    if config.storage.encryption.enabled {
        // Read the master key once at boot, so an unreadable or malformed
        // key fails startup instead of the first recording, and `/startupz`
        // can report the key ready (adr/0017). A key that does not wrap
        // the stored data keys (replaced without `falcon keys rotate`)
        // fails startup too, rather than every read of old footage.
        envelope.check_key().await.map_err(StorageError::from)?;
        envelope.check_store().await.map_err(StorageError::from)?;
        Ok(StorageStack {
            storage: Arc::new(EncryptedStorage::new(base, envelope.clone())),
            media: Arc::new(media.with_encryption(envelope.clone())),
            sealer,
            envelope: Some(envelope),
        })
    } else {
        Ok(StorageStack {
            storage: base,
            media: Arc::new(media),
            sealer,
            envelope: None,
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

/// The disk monitor over every filesystem backend root, if any exists.
pub(super) fn disk_monitor(config: &FalconConfig) -> Option<Arc<DiskMonitor>> {
    // Disk monitor over every filesystem backend root ([storage/interface]):
    // publishes the disk gauges and (as `DiskPressure`) drives the retention
    // sweeper's emergency eviction below `storage.disk_min_free_bytes`. It
    // never feeds `/readyz` (adr/0017). Only built when a filesystem
    // backend exists — S3/memory have no local medium to watch.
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

/// The monitored disks as the health API reads them (adr/0060): footage is
/// written to the primary backend, so that is the one whose filling is
/// forecast.
pub(super) fn storage_disks(
    config: &FalconConfig,
    disk_monitor: &Option<Arc<DiskMonitor>>,
) -> Option<StorageDisks> {
    let monitor = disk_monitor.clone()?;
    let primary = match &config.storage.primary {
        StorageBackendConfig::Filesystem { root } => Some(root.clone()),
        _ => None,
    };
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

    /// adr/0060: the forecast disk is the primary backend's, never a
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
