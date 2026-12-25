//! Off-site backup (adr/0063): the scheduled database snapshots that follow
//! the footage to every replica, and `falcon backup`, which checks what the
//! replicas hold and restores an installation from one.

mod archive;
mod index;
mod restore;
mod schedule;
#[cfg(test)]
mod tests;
mod verify;

use std::path::PathBuf;
use std::sync::Arc;

use eyre::{Result, eyre};
use falcon_core::{FalconConfig, StorageBackendConfig, init_minimal_stderr};
use falcon_db::{Pool, Repositories};
use falcon_storage::{
    ChunkStore, Envelope, Spool, Storage, StorageError, StoreIdentity, StoreRole, store_location,
};
pub(crate) use schedule::spawn as spawn_snapshotter;

/// `falcon backup ...`.
#[derive(Debug, clap::Subcommand)]
pub(crate) enum BackupCommand {
    /// Check that every replica holds what the database says it should: each
    /// stored chunk at its size, and a database snapshot the master key
    /// opens, about as recent as the footage. Chunks still queued are
    /// counted, not failed. Changes nothing.
    /// Exits nonzero when a replica lacks anything.
    Verify(VerifyArgs),
    /// Rebuild a lost server from a replica: the database from its newest
    /// snapshot, then the footage: what that database lists, and what was
    /// recorded after the snapshot. Run it before the first start, with the
    /// configuration and the master key in place. Safe to run again: what is
    /// already restored is left alone.
    Restore(RestoreArgs),
}

#[derive(Debug, Default, clap::Args)]
pub(crate) struct VerifyArgs {
    /// Also read every fragment back and open it, which downloads all the
    /// footage from every replica.
    #[arg(long)]
    pub(crate) read: bool,
}

#[derive(Debug, Default, clap::Args)]
pub(crate) struct RestoreArgs {
    /// The replica to restore from, as `falcon store status` prints it, such
    /// as `s3:...`. May be left out when only one is configured.
    #[arg(long, value_name = "STORE")]
    pub(crate) from: Option<String>,
    /// The snapshot to restore instead of the newest.
    #[arg(long, value_name = "NAME", conflicts_with = "footage_only")]
    pub(crate) snapshot: Option<String>,
    /// Keep the database there is and restore only the footage: with
    /// PostgreSQL, restored by its own tools first, or to refill a replaced
    /// primary disk.
    #[arg(long)]
    pub(crate) footage_only: bool,
}

/// What a command found or did.
#[derive(Debug, Default)]
pub(crate) struct Report {
    pub(crate) lines: Vec<String>,
    /// Whether nothing is missing.
    pub(crate) complete: bool,
}

/// Run `falcon backup`.
///
/// # Errors
///
/// When the configuration, the database or the primary store fails, or
/// anything the database lists is missing or unreadable.
pub(crate) fn run(config_path: Option<PathBuf>, command: &BackupCommand) -> Result<()> {
    let cfg = FalconConfig::load(config_path.as_deref())?;
    // Logs go to stderr; stdout carries only the report.
    let _guard = init_minimal_stderr(&cfg.observability.log_filter)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let report = runtime.block_on(execute(&cfg, command))?;
    println!("{}", report.lines.join("\n"));
    if report.complete {
        Ok(())
    } else {
        Err(eyre!("the backup is not complete"))
    }
}

/// Carry out `command` against the database and stores `cfg` names.
pub(crate) async fn execute(cfg: &FalconConfig, command: &BackupCommand) -> Result<Report> {
    match command {
        BackupCommand::Verify(args) => {
            let (pool, repos) = connect(cfg).await?;
            let result = verify::run(cfg, &repos, args).await;
            pool.shutdown(cfg.database.checkpoint_on_shutdown).await;
            result
        }
        BackupCommand::Restore(args) => restore::run(cfg, args).await,
    }
}

async fn connect(cfg: &FalconConfig) -> Result<(Pool, Repositories)> {
    let pool = Pool::connect(&cfg.database).await?;
    if cfg.database.auto_migrate {
        pool.migrate().await?;
    }
    Ok((pool.clone(), Repositories::from_pool(pool)))
}

/// A configured store as the commands reach it: unguarded, since they read
/// it whoever it belongs to, with the identity to check it by.
struct Reached {
    location: String,
    storage: Arc<dyn Storage>,
    /// `None` for a store in memory.
    identity: Option<Arc<StoreIdentity>>,
}

impl Reached {
    fn new(
        cfg: &FalconConfig,
        backend: &StorageBackendConfig,
        role: StoreRole,
        repos: &Repositories,
    ) -> Result<Self> {
        let storage = crate::store::backend(cfg, backend)?;
        Ok(Self {
            location: location(backend)?,
            identity: crate::store::identity(cfg, backend, role, &storage, repos)?,
            storage,
        })
    }
}

/// The footage in `storage`, opened as playback opens it.
fn footage_store(
    cfg: &FalconConfig,
    storage: Arc<dyn Storage>,
    envelope: &Arc<Envelope>,
) -> ChunkStore {
    let media = ChunkStore::new(storage, Spool::memory());
    if cfg.storage.encryption.enabled {
        media.with_encryption(envelope.clone())
    } else {
        media
    }
}

/// The name a store goes by in the outbox and in every report.
pub(crate) fn location(backend: &StorageBackendConfig) -> Result<String, StorageError> {
    Ok(store_location(backend)?.unwrap_or_else(|| backend.kind().to_string()))
}
