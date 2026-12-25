//! Footage the replica holds that the database does not know as stored: what
//! was recorded after the backup the database came from. Each chunk carries
//! the rows it needs (adr/0087), and they are added here.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use eyre::{Result, WrapErr as _};
use falcon_core::{CameraId, FalconConfig};
use falcon_db::{ChunkFootage, DbError, ReplicationOp, Repositories};
use falcon_record::{camera_of_key, footage_of_index};
use falcon_storage::{
    ChunkStore, EncryptionError, ObjectMetadata, Storage, StorageError, StorageKey,
};
use futures::{StreamExt as _, TryStreamExt as _};
use jiff::Timestamp;

use super::super::{footage_store, location};
use super::{COPIES, PAGE, SHOWN};

/// How a chunk's key ends.
const CHUNK: &str = ".chunk";

/// What became of the chunks the database did not have as stored.
#[derive(Default)]
pub(super) struct Newer {
    /// Taken in.
    added: usize,
    /// When the last of them ends.
    until: Option<Timestamp>,
    /// Sealed under a data key the database lacks.
    keyless: usize,
    /// Without an index: sealed before chunks carried one, or not ours.
    unindexed: usize,
    /// The replica is still owed their deletion.
    deleted: usize,
    /// Of cameras the database lacks.
    cameras: BTreeMap<CameraId, usize>,
    /// Keys whose index does not open or makes no sense, and why.
    pub(super) damaged: Vec<String>,
}

/// What a chunk says of itself.
enum Found {
    Footage(Box<ChunkFootage>),
    Keyless,
    Unindexed,
    Deleted,
    Damaged(String),
    /// Deleted since it was listed.
    Gone,
}

impl Newer {
    /// Add to the database every chunk of `stored`, what the replica at
    /// `from` holds, that it does not have as sealed. A chunk it has as
    /// open was being written when it was backed up, and is completed.
    pub(super) async fn take_in(
        cfg: &FalconConfig,
        repos: &Repositories,
        source: Arc<dyn Storage>,
        from: &str,
        stored: &[ObjectMetadata],
    ) -> Result<Self> {
        let sealed = sealed(repos).await?;
        let media = footage_store(cfg, source, &crate::keys::envelope(cfg, repos));
        let unlisted = stored.iter().filter(|object| {
            let key = object.key.as_str();
            key.ends_with(CHUNK) && !sealed.contains(key)
        });
        let mut reads = futures::stream::iter(unlisted)
            .map(|object| async {
                let found = read(repos, &media, from, object).await;
                found.map(|found| (object.key.as_str(), found))
            })
            .buffer_unordered(COPIES);
        let others = others(cfg, repos, from).await?;
        let mut newer = Self::default();
        while let Some((key, found)) = reads.try_next().await? {
            match found {
                Found::Footage(footage) => newer.add(repos, &others, &footage).await?,
                Found::Keyless => newer.keyless += 1,
                Found::Unindexed => newer.unindexed += 1,
                Found::Deleted => newer.deleted += 1,
                Found::Damaged(why) => newer.damaged.push(format!("{key}: {why}")),
                Found::Gone => {}
            }
        }
        newer.damaged.sort();
        Ok(newer)
    }

    /// Add one chunk, and owe it to the `others`.
    async fn add(
        &mut self,
        repos: &Repositories,
        others: &[String],
        footage: &ChunkFootage,
    ) -> Result<()> {
        let chunk = &footage.chunk;
        if repos.cameras.get(chunk.camera_id).await?.is_none() {
            *self.cameras.entry(chunk.camera_id).or_default() += 1;
            return Ok(());
        }
        // Owed before the rows are there: a run cut short between the two
        // would find the chunk known and owe nothing.
        let mut keys = vec![chunk.storage_key.clone()];
        keys.extend(footage.recording.init_storage_key.clone());
        for other in others {
            repos
                .replication
                .enqueue_backfill(other, &keys, Timestamp::now())
                .await?;
        }
        match repos.chunks.restore(footage).await {
            Ok(false) => {}
            Ok(true) => {
                self.added += 1;
                self.until = self.until.max(Some(chunk.ended_at));
            }
            Err(DbError::Conflict { .. }) => self.damaged.push(format!(
                "{}: its index names footage of another chunk",
                chunk.storage_key
            )),
            Err(e) => return Err(e).wrap_err_with(|| format!("adding {}", chunk.storage_key)),
        }
        Ok(())
    }

    /// How many chunks were left in the replica.
    pub(super) fn left(&self) -> usize {
        self.keyless
            + self.unindexed
            + self.deleted
            + self.damaged.len()
            + self.cameras.values().sum::<usize>()
    }

    /// Say what was done with footage of the replica at `from`, and what was
    /// not.
    pub(super) fn describe(&self, from: &str, lines: &mut Vec<String>) {
        if let Some(until) = self.until {
            lines.push(format!(
                "added {} chunk(s) of footage this database did not list, up to {until}. A hold \
                 made after the backup is lost: they are kept only as long as other event \
                 footage, so hold again what must be kept longer",
                self.added
            ));
        }
        if self.keyless > 0 {
            lines.push(format!(
                "{} chunk(s) in {from} were sealed under data keys made after the backup, which \
                 went with the database: they cannot be opened, and were left there",
                self.keyless
            ));
        }
        if self.unindexed > 0 {
            lines.push(format!(
                "{} chunk(s) in {from} are not in this database and carry no index, as those \
                 stored by an earlier version: they cannot be added, and were left there",
                self.unindexed
            ));
        }
        for (camera, chunks) in &self.cameras {
            lines.push(format!(
                "{chunks} chunk(s) in {from} are of camera {camera}, which this database does \
                 not have: to add them, add the camera again under that id with `falcon config \
                 import`, then run `falcon backup restore --footage-only`"
            ));
        }
        if self.deleted > 0 {
            lines.push(format!(
                "{} chunk(s) in {from} were deleted, which it has yet to be told, and were not \
                 brought back",
                self.deleted
            ));
        }
        let damaged = self.damaged.iter().take(SHOWN);
        lines.extend(damaged.map(|why| format!("not added from {from}: {why}")));
        let hidden = self.damaged.len().saturating_sub(SHOWN);
        if hidden > 0 {
            lines.push(format!("and {hidden} more"));
        }
    }
}

/// Every chunk the database has as sealed.
async fn sealed(repos: &Repositories) -> Result<HashSet<String>> {
    let mut sealed = HashSet::new();
    let mut after = String::new();
    loop {
        let page = repos.replication.sealed_chunks(&after, PAGE).await?;
        let Some((last, _)) = page.last() else {
            return Ok(sealed);
        };
        after.clone_from(last);
        sealed.extend(page.into_iter().map(|(key, _)| key));
    }
}

/// Read what `object`, a chunk in the replica at `from`, says of itself.
async fn read(
    repos: &Repositories,
    media: &ChunkStore,
    from: &str,
    object: &ObjectMetadata,
) -> Result<Found> {
    let key: &StorageKey = &object.key;
    if repos.replication.owed(from, key.as_str()).await? == Some(ReplicationOp::Delete) {
        return Ok(Found::Deleted);
    }
    let Some(camera) = camera_of_key(key.as_str()) else {
        return Ok(Found::Unindexed);
    };
    let index = match media.read_index(key, camera, object.size).await {
        Ok(Some(index)) => index,
        Ok(None) => return Ok(Found::Unindexed),
        Err(StorageError::NotFound { .. }) => return Ok(Found::Gone),
        Err(StorageError::Encryption(EncryptionError::UnknownDek(_))) => {
            return Ok(Found::Keyless);
        }
        Err(StorageError::Encryption(
            e @ (EncryptionError::OpenFailed
            | EncryptionError::WrongScope { .. }
            | EncryptionError::UnknownFormat(_)
            | EncryptionError::PayloadTooShort { .. }),
        )) => return Ok(Found::Damaged(format!("its index does not open: {e}"))),
        Err(e) => return Err(e).wrap_err_with(|| format!("reading the index of {key}")),
    };
    Ok(match footage_of_index(key, camera, object.size, &index) {
        Ok(footage) => Found::Footage(Box::new(footage)),
        Err(e) => Found::Damaged(e.to_string()),
    })
}

/// The replicas other than `from`. They are owed what is added: they may lack
/// it, and nothing else would send it to one this database knows.
async fn others(cfg: &FalconConfig, repos: &Repositories, from: &str) -> Result<Vec<String>> {
    let replicas = cfg.storage.replicas.iter().map(location);
    let mut replicas = replicas.collect::<Result<Vec<_>, _>>()?;
    if replicas.len() > 1 {
        // As the server does when it starts: one configured since the
        // backup is not yet a target.
        repos
            .replication
            .set_targets(&replicas, Timestamp::now())
            .await?;
    }
    replicas.retain(|replica| replica != from);
    Ok(replicas)
}
