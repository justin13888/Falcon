//! `falcon backup restore`: rebuild a lost server from a replica. The
//! database comes first, since it says which footage there is, then the
//! stores are settled with it (adr/0061), then the footage is copied back.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eyre::{Result, WrapErr as _, bail, ensure, eyre};
use falcon_core::{DatabaseConfig, FalconConfig};
use falcon_db::{Pool, Repositories};
use falcon_storage::{
    ContentType, Envelope, MemoryDekStore, SNAPSHOT_PREFIX, Storage, StorageError, StorageKey,
    StoreIdentity, StoreMismatch, StoreRole, build_key_vault,
};
use futures::{StreamExt as _, TryStreamExt as _};

use super::archive::Archive;
use super::{Reached, Report, RestoreArgs, connect, location};

/// Rows and objects read at a time.
const PAGE: u32 = 1000;
/// Objects copied at once.
const COPIES: usize = 8;
/// Missing objects printed; the rest are counted.
const SHOWN: usize = 20;
const FOOTAGE_PREFIX: &str = "cameras/";

/// Restore the installation `cfg` describes.
pub(super) async fn run(cfg: &FalconConfig, args: &RestoreArgs) -> Result<Report> {
    let mut report = Report::default();
    let from = select(cfg, args.from.as_deref())?;
    if !args.footage_only {
        let Some(path) = cfg.database.sqlite_path() else {
            bail!(
                "only a SQLite file has snapshots: restore this database with its own tools, then \
                 run `falcon backup restore --footage-only`"
            );
        };
        let source = crate::store::backend(cfg, from)?;
        let name = restore_database(cfg, source, &path, args.snapshot.as_deref()).await?;
        report
            .lines
            .push(format!("restored {} from snapshot {name}", path.display()));
    }
    let (pool, repos) = connect(cfg).await?;
    let restored = restore_footage(cfg, &repos, &location(from)?, &mut report).await;
    pool.shutdown(cfg.database.checkpoint_on_shutdown).await;
    restored?;
    Ok(report)
}

/// The replica named, or the only one there is.
fn select<'a>(
    cfg: &'a FalconConfig,
    name: Option<&str>,
) -> Result<&'a falcon_core::StorageBackendConfig> {
    let mut known = Vec::new();
    for replica in &cfg.storage.replicas {
        known.push((location(replica)?, replica));
    }
    let names = || {
        let names: Vec<&str> = known.iter().map(|(name, _)| name.as_str()).collect();
        names.join(", ")
    };
    match (name, known.as_slice()) {
        (_, []) => Err(eyre!("no replica is configured to restore from")),
        (None, [(_, only)]) => Ok(only),
        (None, _) => Err(eyre!("name one of the replicas with --from: {}", names())),
        (Some(name), _) => known
            .iter()
            .find(|(location, _)| location == name)
            .map(|(_, replica)| *replica)
            .ok_or_else(|| eyre!("no replica {name} is configured; there is: {}", names())),
    }
}

/// Write the snapshot called `name`, or the newest, to `path`. Returns its
/// name.
async fn restore_database(
    cfg: &FalconConfig,
    source: Arc<dyn Storage>,
    path: &Path,
    name: Option<&str>,
) -> Result<String> {
    // A write-ahead log left behind would be replayed into the restored
    // file, so it counts as a database too.
    for suffix in ["", "-wal", "-shm"] {
        let there = beside(path, suffix);
        ensure!(
            !there.exists(),
            "{} exists: move it away to restore a snapshot in its place, or keep it with \
             --footage-only",
            there.display()
        );
    }
    let envelope = Envelope::new(
        build_key_vault(&cfg.storage.encryption.key_vault),
        // Snapshots need the master key alone.
        Arc::new(MemoryDekStore::default()),
    );
    let archive = Archive::new(source, Arc::new(envelope));
    let snapshot = match name {
        Some(name) => archive.open(name).await?,
        None => match archive.newest().await {
            Ok(newest) => newest.ok_or_else(|| eyre!("the replica holds no whole snapshot"))?,
            Err(e) => {
                let found = archive.list().await?;
                let names: Vec<&str> = found.iter().map(|f| f.name.as_str()).collect();
                return Err(e.wrap_err(format!(
                    "the newest snapshot does not open; name another with --snapshot: {}",
                    names.join(", ")
                )));
            }
        },
    };

    // Decrypted beside the database and renamed once it is whole and
    // checked, so an interrupted restore leaves no database behind.
    let partial = beside(path, ".restoring");
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(&partial)
        .await
        .wrap_err_with(|| format!("creating {}", partial.display()))?;
    archive.extract(&snapshot, &mut file).await?;
    file.sync_all().await?;
    drop(file);
    // Connecting runs SQLite's own integrity check.
    let checked = Pool::connect(&DatabaseConfig {
        url: format!("sqlite://{}", partial.display()),
        ..cfg.database.clone()
    })
    .await
    .wrap_err("checking the restored database")?;
    checked.shutdown(true).await;
    tokio::fs::rename(&partial, path).await?;
    Ok(snapshot.name)
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Copy to the primary everything the database lists that `from` holds and
/// the primary lacks.
async fn restore_footage(
    cfg: &FalconConfig,
    repos: &Repositories,
    from: &str,
    report: &mut Report,
) -> Result<()> {
    let mut source = None;
    for replica in &cfg.storage.replicas {
        let replica = Reached::new(cfg, replica, StoreRole::Replica, repos)?;
        if let Some(line) = settle_replica(&replica).await {
            report.lines.push(line);
        }
        if replica.location == from {
            source = Some(replica.storage);
        }
    }
    let source = source.ok_or_else(|| eyre!("no replica {from} is configured"))?;
    let primary = Reached::new(cfg, &cfg.storage.primary, StoreRole::Primary, repos)?;
    if let Some(identity) = &primary.identity {
        settle_emptied(identity).await?;
    }
    for fallback in &cfg.storage.fallbacks {
        let fallback = Reached::new(cfg, fallback, StoreRole::Fallback, repos)?;
        if let Some(identity) = &fallback.identity
            && let Err(e) = settle_emptied(identity).await
        {
            report.lines.push(format!("{e:#}"));
        }
    }

    let copier = Copier {
        source: source.as_ref(),
        primary: primary.storage.as_ref(),
    };
    let mut known = HashSet::new();
    let mut tally = Tally::default();
    let mut after = String::new();
    loop {
        let page = repos.replication.sealed_chunks(&after, PAGE).await?;
        let Some((last, _)) = page.last() else { break };
        after.clone_from(last);
        known.extend(page.iter().map(|(key, _)| key.clone()));
        let wanted = page.into_iter().map(|(key, size)| (key, Some(size)));
        copier.copy(wanted, &mut tally).await?;
    }
    let inits = repos.replication.init_segments().await?;
    known.extend(inits.iter().cloned());
    copier
        .copy(inits.into_iter().map(|key| (key, None)), &mut tally)
        .await?;
    // A chunk open when the snapshot was taken may have been sealed and
    // copied since: boot recovery then finds it in the primary. One that was
    // not is lost with the spool, and is no fault of the replica's.
    let open = repos.chunks.list_open(u32::MAX).await?;
    known.extend(open.iter().map(|open| open.chunk.storage_key.clone()));
    let mut unsealed = Tally::default();
    copier
        .copy(
            open.into_iter().map(|open| (open.chunk.storage_key, None)),
            &mut unsealed,
        )
        .await?;
    tally.copied += unsealed.copied;
    // Stills are the footage's pictures, not the record: one that is missing
    // is not reported.
    let mut stills = Tally::default();
    let mut after = String::new();
    loop {
        let page = repos.replication.stills(&after, PAGE).await?;
        let Some(last) = page.last() else { break };
        after.clone_from(last);
        let wanted = page.into_iter().map(|key| (key, None));
        copier.copy(wanted, &mut stills).await?;
    }
    tally.copied += stills.copied;
    tally.present += stills.present;
    // Snapshots come along, so the server goes on pruning them.
    let snapshots = listing(source.as_ref(), SNAPSHOT_PREFIX).await?;
    copier
        .copy(
            snapshots.into_iter().map(|key| (key, None)),
            &mut Tally::default(),
        )
        .await?;

    report.lines.push(format!(
        "copied {} object(s) from {from} to {}; {} already there",
        tally.copied, primary.location, tally.present
    ));
    let hidden = tally.missing.len().saturating_sub(SHOWN);
    report.complete = tally.missing.is_empty();
    let shown = tally.missing.iter().take(SHOWN);
    report
        .lines
        .extend(shown.map(|key| format!("{key} is not in {from} as the database has it")));
    if hidden > 0 {
        report.lines.push(format!("and {hidden} more"));
    }
    if !report.complete {
        report.lines.push(
            "footage that retention deleted after this database was backed up is listed as \
             missing too, and is no loss: see the backup page of the documentation"
                .to_string(),
        );
    }
    let newer = listing(source.as_ref(), FOOTAGE_PREFIX)
        .await?
        .into_iter()
        .filter(|key| !known.contains(key))
        .count();
    if newer > 0 {
        report.lines.push(format!(
            "{newer} object(s) in {from} are not in this database, such as footage recorded after \
             the snapshot; they were left there"
        ));
    }
    Ok(())
}

/// Take back a replica that differs from the database only because the
/// database was restored. Any other refusal is the operator's to settle, and
/// does not stop the footage being read.
async fn settle_replica(replica: &Reached) -> Option<String> {
    let identity = replica.identity.as_ref()?;
    let location = &replica.location;
    let settled = match identity.check().await {
        Ok(()) => return None,
        Err(StorageError::StoreRefused {
            cause:
                StoreMismatch::DatabaseOlder { .. }
                | StoreMismatch::Diverged(_)
                | StoreMismatch::UnknownStore(_),
            ..
        }) => identity.adopt().await,
        Err(e) => Err(e),
    };
    Some(match settled {
        Ok(()) => format!("adopted {location} as this database's"),
        Err(e) => format!("{e}; settle it with `falcon store`"),
    })
}

/// Begin a store that was lost anew when it is empty. One that holds footage
/// is only taken over by `falcon store adopt`.
async fn settle_emptied(identity: &StoreIdentity) -> Result<()> {
    let Err(refused) = identity.check().await else {
        return Ok(());
    };
    if !matches!(refused, StorageError::StoreRefused { .. }) {
        return Err(refused.into());
    }
    match identity.initialise().await {
        Err(StorageError::StoreRefused {
            cause: StoreMismatch::HoldsFootage,
            ..
        }) => Err(eyre!(
            "{refused}; it holds footage, so take it over with `falcon store adopt {0}`, then run \
             `falcon backup restore --footage-only`",
            identity.location()
        )),
        begun => Ok(begun?),
    }
}

/// Every key under `prefix` in `storage`.
async fn listing(storage: &dyn Storage, prefix: &str) -> Result<Vec<String>> {
    let mut keys: Vec<String> = Vec::new();
    loop {
        let page = storage
            .list(prefix.to_string(), keys.last().cloned(), PAGE as usize)
            .await?;
        if page.is_empty() {
            return Ok(keys);
        }
        keys.extend(page.into_iter().map(|object| object.key.into_string()));
    }
}

#[derive(Default)]
struct Tally {
    copied: u64,
    present: u64,
    missing: Vec<String>,
}

enum Copied {
    Now,
    Before,
    /// The source lacks it, or holds it at another size.
    Missing(String),
}

struct Copier<'a> {
    source: &'a dyn Storage,
    primary: &'a dyn Storage,
}

impl Copier<'_> {
    async fn copy(
        &self,
        wanted: impl Iterator<Item = (String, Option<u64>)>,
        tally: &mut Tally,
    ) -> Result<()> {
        let mut copies = futures::stream::iter(wanted)
            .map(|(key, size)| self.copy_one(key, size))
            .buffer_unordered(COPIES);
        while let Some(copied) = copies.try_next().await? {
            match copied {
                Copied::Now => tally.copied += 1,
                Copied::Before => tally.present += 1,
                Copied::Missing(key) => tally.missing.push(key),
            }
        }
        tally.missing.sort();
        Ok(())
    }

    async fn copy_one(&self, key: String, size: Option<u64>) -> Result<Copied> {
        let stored = StorageKey::new(&*key)?;
        if let Some(there) = self.primary.head(&stored).await?
            && size.is_none_or(|size| size == there.size)
        {
            return Ok(Copied::Before);
        }
        let body = match self.source.get(&stored).await {
            Ok(body) => body,
            Err(StorageError::NotFound { .. }) => return Ok(Copied::Missing(key)),
            Err(e) => return Err(e.into()),
        };
        if size.is_some_and(|size| size != body.len() as u64) {
            return Ok(Copied::Missing(key));
        }
        self.primary
            .put(&stored, body, ContentType::octet_stream())
            .await
            .wrap_err_with(|| format!("restoring {key}"))?;
        Ok(Copied::Now)
    }
}
