//! The `db-snapshot` task (adr/0062): a snapshot of the SQLite database
//! every `storage.snapshots.interval`, stored like footage and so
//! replicated like it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eyre::{Result, WrapErr as _};
use falcon_core::{
    Clock, EventBus, FalconConfig, GracefulShutdown, HealthSignal, SnapshotConfig,
    StorageBackendConfig, spawn_supervised,
};
use falcon_db::{Backend, Pool, Repositories};
use falcon_storage::{EncryptionError, Storage};
use jiff::Timestamp;
use metrics::{counter, gauge};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::archive::Archive;

/// The wait after a snapshot that failed, unless the interval is shorter.
const RETRY: Duration = Duration::from_secs(300);
/// Where the database is copied to before it is sealed, in the spool
/// directory, whose own entries live in another subdirectory.
const STAGING: &str = "db-snapshot";

/// Takes snapshots of `pool` and keeps the newest `keep` of them.
pub(crate) struct Snapshotter {
    pool: Pool,
    archive: Archive,
    config: SnapshotConfig,
    staging: PathBuf,
}

impl Snapshotter {
    pub(super) fn new(
        pool: Pool,
        archive: Archive,
        config: SnapshotConfig,
        spool_dir: &Path,
    ) -> Self {
        Self {
            pool,
            archive,
            config,
            staging: spool_dir.join(STAGING),
        }
    }

    /// Take a snapshot if one is due at `now`. Returns how long until the
    /// next is.
    pub(super) async fn tick(&self, now: Timestamp) -> Result<Duration> {
        if let Some(taken) = self.last_taken().await? {
            set_last_success(taken);
            // A time ahead of the clock says nothing: take one now.
            let age = Duration::try_from(now.duration_since(taken)).unwrap_or(Duration::MAX);
            if let Some(left) = self.config.interval.checked_sub(age)
                && !left.is_zero()
            {
                return Ok(left);
            }
        }
        self.take(now).await?;
        Ok(self.config.interval)
    }

    /// When the newest snapshot the configured master key opens was taken.
    /// After `falcon keys rotate` there is none, so one follows at once: the
    /// older ones need the old key. So does one after a damaged snapshot.
    async fn last_taken(&self) -> Result<Option<Timestamp>> {
        match self.archive.newest().await {
            Ok(newest) => Ok(newest.map(|snapshot| snapshot.manifest.created_at)),
            Err(e) if is_unopenable(&e) => {
                warn!(
                    error = format!("{e:#}"),
                    "the newest snapshot does not open; taking another"
                );
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn take(&self, now: Timestamp) -> Result<()> {
        // What a process that died part-way left. This task is the one
        // writer, so nothing unfinished is still being written.
        for found in self.archive.list().await? {
            if !found.has_manifest() {
                self.archive.remove(&found).await?;
            }
        }
        self.clear_staging().await?;
        let written = self.copy_and_store(now).await;
        self.clear_staging().await?;
        let snapshot = written?;
        info!(%snapshot, "database snapshot stored");
        set_last_success(now);

        // Never the one just stored, even where the clock stepped back and
        // the others are dated after it.
        let mut others = self.archive.list().await?;
        others.retain(|found| found.name != snapshot);
        let excess = (others.len() + 1).saturating_sub(self.config.keep as usize);
        for old in others.iter().take(excess) {
            self.archive.remove(old).await?;
        }
        Ok(())
    }

    /// Copy the database to the staging directory, which only this user can
    /// read, and store the copy.
    async fn copy_and_store(&self, now: Timestamp) -> Result<String> {
        let mut dir = tokio::fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        dir.mode(0o700);
        dir.create(&self.staging)
            .await
            .wrap_err_with(|| format!("creating {}", self.staging.display()))?;
        let copy = self.staging.join("falcon.sqlite");
        self.pool.snapshot_into(&copy).await?;
        self.archive.write(&copy, now).await
    }

    async fn clear_staging(&self) -> Result<()> {
        match tokio::fs::remove_dir_all(&self.staging).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).wrap_err_with(|| format!("clearing {}", self.staging.display()))
            }
            _ => Ok(()),
        }
    }
}

/// Whether the master key was read but does not open the snapshot.
fn is_unopenable(error: &eyre::Report) -> bool {
    matches!(
        error.downcast_ref::<EncryptionError>(),
        Some(
            EncryptionError::ForeignSnapshot { .. }
                | EncryptionError::OpenFailed
                | EncryptionError::PayloadTooShort { .. }
                | EncryptionError::UnknownFormat(_)
        )
    )
}

fn set_last_success(at: Timestamp) {
    gauge!("falcon_snapshot_last_success_timestamp_seconds").set(at.as_second() as f64);
}

/// Start the `db-snapshot` task. `None` when there is nothing it could back
/// up or nowhere off-site to send it: snapshots off, no replica, a store in
/// memory, or a database that is not a SQLite file.
pub(crate) fn spawn(
    config: &FalconConfig,
    pool: &Pool,
    storage: &Arc<dyn Storage>,
    repos: &Repositories,
    event_bus: &Arc<dyn EventBus>,
    clock: &Arc<dyn Clock>,
    shutdown: &GracefulShutdown,
) -> Option<JoinHandle<()>> {
    let stores = &config.storage;
    if !stores.snapshots.enabled
        || stores.replicas.is_empty()
        || matches!(stores.primary, StorageBackendConfig::Memory)
    {
        return None;
    }
    if pool.backend() == Backend::Postgres {
        info!("PostgreSQL is not snapshotted; back it up with its own tools");
        return None;
    }
    config.database.sqlite_path()?;
    let snapshotter = Arc::new(Snapshotter::new(
        pool.clone(),
        // An envelope of its own: snapshots are sealed whether or not
        // footage is.
        Archive::new(storage.clone(), crate::keys::envelope(config, repos)),
        stores.snapshots.clone(),
        &stores.spool_dir,
    ));
    let health = Arc::new(HealthSignal::new("storage:snapshots", event_bus.clone()));
    let clock = clock.clone();
    let cancel = shutdown.child_token();
    let task = move || {
        let (snapshotter, health) = (snapshotter.clone(), health.clone());
        let (clock, cancel) = (clock.clone(), cancel.clone());
        async move {
            loop {
                let taken = tokio::select! {
                    () = cancel.cancelled() => break,
                    taken = snapshotter.tick(clock.now()) => taken,
                };
                let wait = report(taken, &health, snapshotter.config.interval);
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = clock.sleep(wait) => {}
                }
            }
        }
    };
    Some(spawn_supervised("db-snapshot", shutdown.clone(), task))
}

/// Publish how a tick went. Returns the wait until the next.
pub(super) fn report(
    taken: Result<Duration>,
    health: &HealthSignal,
    interval: Duration,
) -> Duration {
    match taken {
        Ok(wait) => {
            health.recover("database snapshots work again");
            wait
        }
        Err(e) => {
            counter!("falcon_snapshot_failures_total").increment(1);
            warn!(
                error = format!("{e:#}"),
                "database snapshot failed; will retry"
            );
            health.degrade(format!("the database is not being backed up: {e:#}"));
            RETRY.min(interval)
        }
    }
}
