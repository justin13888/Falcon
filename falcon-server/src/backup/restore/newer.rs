//! Footage the replica holds that the database does not know as stored: what
//! was recorded after the backup the database came from. Each chunk carries
//! the rows it needs (adr/0087), and they are added here.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use eyre::{Result, WrapErr as _};
use falcon_core::{CameraId, FalconConfig};
use falcon_db::{ChunkFootage, DbError, ReplicationOp, Repositories};
use falcon_storage::{ChunkStore, ObjectMetadata, Storage};
use futures::{StreamExt as _, TryStreamExt as _};
use jiff::Timestamp;

use super::super::index::{ANOTHERS, Indexed, read_index};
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
    damaged: Vec<String>,
    /// Those the database has as open and cannot complete. They are copied
    /// all the same, and boot recovery seals the fragments it lists.
    unfinished: usize,
    /// Keys of the unfinished whose index is damaged, and why.
    unfinished_damaged: Vec<String>,
}

/// What a listed chunk is.
enum Found {
    Stored(Indexed),
    /// The replica is still owed its deletion.
    Deleted,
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
        let open = repos.chunks.list_open(u32::MAX).await?;
        let open: HashSet<&str> = open.iter().map(|o| o.chunk.storage_key.as_str()).collect();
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
            let open = open.contains(key);
            let damaged = match found {
                Found::Stored(Indexed::Footage(footage)) => {
                    newer.add(repos, &others, &footage).await?
                }
                Found::Stored(Indexed::Damaged(why)) => Some(why),
                Found::Stored(Indexed::Gone) => None,
                Found::Stored(Indexed::Keyless | Indexed::Absent) | Found::Deleted if open => {
                    newer.unfinished += 1;
                    None
                }
                Found::Stored(Indexed::Keyless) => {
                    newer.keyless += 1;
                    None
                }
                Found::Stored(Indexed::Absent) => {
                    newer.unindexed += 1;
                    None
                }
                Found::Deleted => {
                    newer.deleted += 1;
                    None
                }
            };
            if let Some(why) = damaged {
                let why = format!("{key}: {why}");
                if open {
                    newer.unfinished += 1;
                    newer.unfinished_damaged.push(why);
                } else {
                    newer.damaged.push(why);
                }
            }
        }
        newer.damaged.sort();
        newer.unfinished_damaged.sort();
        Ok(newer)
    }

    /// Add one chunk, and owe it to the `others`. Returns why its index is
    /// refused, if the rows there are refuse it.
    async fn add(
        &mut self,
        repos: &Repositories,
        others: &[String],
        footage: &ChunkFootage,
    ) -> Result<Option<String>> {
        let chunk = &footage.chunk;
        if repos.cameras.get(chunk.camera_id).await?.is_none() {
            *self.cameras.entry(chunk.camera_id).or_default() += 1;
            return Ok(None);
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
            Err(DbError::Conflict { .. }) => return Ok(Some(ANOTHERS.to_string())),
            Err(e) => return Err(e).wrap_err_with(|| format!("adding {}", chunk.storage_key)),
        }
        Ok(None)
    }

    /// Whether no index was damaged.
    pub(super) fn intact(&self) -> bool {
        self.damaged.is_empty() && self.unfinished_damaged.is_empty()
    }

    /// How many chunks were left in the replica. The unfinished were not.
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
        if self.unfinished > 0 {
            lines.push(format!(
                "{} chunk(s) in {from} were still being recorded at the backup and have no index \
                 that can be used: they were copied, but only the fragments this database lists \
                 will play, once the server has started",
                self.unfinished
            ));
        }
        for (outcome, damaged) in [
            ("not added", &self.damaged),
            ("not completed", &self.unfinished_damaged),
        ] {
            let shown = damaged.iter().take(SHOWN);
            lines.extend(shown.map(|why| format!("{outcome} from {from}: {why}")));
            let hidden = damaged.len().saturating_sub(SHOWN);
            if hidden > 0 {
                lines.push(format!("and {hidden} more"));
            }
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
    let key = object.key.as_str();
    if repos.replication.owed(from, key).await? == Some(ReplicationOp::Delete) {
        return Ok(Found::Deleted);
    }
    read_index(media, &object.key, object.size)
        .await
        .map(Found::Stored)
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
