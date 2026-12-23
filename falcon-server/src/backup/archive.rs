//! Database snapshots as objects in a store (adr/0062):
//! `database/<name>/part-NNNNN`, then `database/<name>/manifest`, each
//! sealed under the master key. The manifest is written last and deleted
//! first, so a snapshot without one was never finished, or is going.

use std::path::Path;
use std::sync::Arc;

use eyre::{Result, WrapErr as _, ensure};
use falcon_storage::{
    ContentType, Envelope, SNAPSHOT_PREFIX, SnapshotCipher, SnapshotPart, Storage, StorageKey,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// How much of the database one part holds: what is sealed, sent and held
/// in memory at a time.
pub(super) const PART_SIZE: u64 = 16 * 1024 * 1024;
const LIST_PAGE: usize = 1000;
const MANIFEST: &str = "manifest";

/// What a snapshot holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub(super) created_at: Timestamp,
    /// The database file's size in bytes.
    pub(super) size: u64,
    pub(super) parts: u32,
}

/// A snapshot found in a store, finished or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    /// Its UTC time, then random digits, so names sort by age.
    pub(super) name: String,
    objects: Vec<StorageKey>,
}

impl Found {
    fn holds(&self, object: &str) -> bool {
        let key = format!("{SNAPSHOT_PREFIX}{}/{object}", self.name);
        self.objects.iter().any(|o| o.as_str() == key)
    }

    pub(super) fn has_manifest(&self) -> bool {
        self.holds(MANIFEST)
    }
}

/// A snapshot whose manifest opened.
#[derive(Debug)]
pub(super) struct Opened {
    pub(super) name: String,
    pub(super) manifest: Manifest,
    cipher: SnapshotCipher,
}

/// The snapshots of one store.
pub(super) struct Archive {
    storage: Arc<dyn Storage>,
    envelope: Arc<Envelope>,
}

impl Archive {
    pub(super) fn new(storage: Arc<dyn Storage>, envelope: Arc<Envelope>) -> Self {
        Self { storage, envelope }
    }

    /// Every snapshot in the store, oldest first.
    pub(super) async fn list(&self) -> Result<Vec<Found>> {
        let mut found: Vec<Found> = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .storage
                .list(SNAPSHOT_PREFIX.to_string(), after, LIST_PAGE)
                .await
                .wrap_err("listing the snapshots")?;
            let Some(last) = page.last() else { break };
            after = Some(last.key.as_str().to_string());
            for object in page {
                let Some((name, _)) = object
                    .key
                    .as_str()
                    .strip_prefix(SNAPSHOT_PREFIX)
                    .and_then(|rest| rest.split_once('/'))
                else {
                    continue;
                };
                match found.last_mut() {
                    Some(last) if last.name == name => last.objects.push(object.key),
                    _ => found.push(Found {
                        name: name.to_string(),
                        objects: vec![object.key],
                    }),
                }
            }
        }
        Ok(found)
    }

    /// Store the database file at `path`, a copy nothing writes to, as the
    /// snapshot of `at`. Returns its name.
    pub(super) async fn write(&self, path: &Path, at: Timestamp) -> Result<String> {
        self.write_parts(path, at, PART_SIZE).await
    }

    pub(super) async fn write_parts(
        &self,
        path: &Path,
        at: Timestamp,
        part_size: u64,
    ) -> Result<String> {
        let name = format!(
            "{}-{:08x}",
            at.strftime("%Y%m%dT%H%M%SZ"),
            rand::random::<u32>()
        );
        let cipher = self.envelope.snapshot_cipher(&name).await?;
        let mut file = tokio::fs::File::open(path).await?;
        let mut manifest = Manifest {
            created_at: at,
            size: 0,
            parts: 0,
        };
        loop {
            let mut plain = Vec::new();
            let read = (&mut file).take(part_size).read_to_end(&mut plain).await?;
            if read == 0 {
                break;
            }
            let part = SnapshotPart::Data(manifest.parts);
            self.put(
                &name,
                &part_name(manifest.parts),
                cipher.seal(part, &plain)?,
            )
            .await?;
            manifest.size += plain.len() as u64;
            manifest.parts += 1;
        }
        let sealed = cipher.seal(SnapshotPart::Manifest, &serde_json::to_vec(&manifest)?)?;
        self.put(&name, MANIFEST, sealed).await?;
        Ok(name)
    }

    async fn put(&self, name: &str, object: &str, sealed: Vec<u8>) -> Result<()> {
        self.storage
            .put(
                &key(name, object)?,
                sealed.into(),
                ContentType::octet_stream(),
            )
            .await
            .wrap_err_with(|| format!("storing {object} of snapshot {name}"))
    }

    /// Read the manifest of the snapshot called `name`.
    pub(super) async fn open(&self, name: &str) -> Result<Opened> {
        let cipher = self.envelope.snapshot_cipher(name).await?;
        let sealed = self
            .storage
            .get(&key(name, MANIFEST)?)
            .await
            .wrap_err_with(|| format!("reading the manifest of snapshot {name}"))?;
        let plain = cipher
            .open(SnapshotPart::Manifest, &sealed)
            .wrap_err_with(|| format!("opening the manifest of snapshot {name}"))?;
        Ok(Opened {
            name: name.to_string(),
            manifest: serde_json::from_slice(&plain)?,
            cipher,
        })
    }

    /// The newest snapshot with every part it counts, passing over ones not
    /// all here yet. `None` when there is none.
    pub(super) async fn newest(&self) -> Result<Option<Opened>> {
        for found in self.list().await?.iter().rev() {
            if !found.has_manifest() {
                continue;
            }
            let opened = self.open(&found.name).await?;
            if (0..opened.manifest.parts).all(|n| found.holds(&part_name(n))) {
                return Ok(Some(opened));
            }
        }
        Ok(None)
    }

    /// Write the database file `snapshot` holds to `out`. Fails unless every
    /// byte is the one that was stored.
    pub(super) async fn extract(
        &self,
        snapshot: &Opened,
        out: &mut (dyn AsyncWrite + Send + Unpin),
    ) -> Result<()> {
        let Opened {
            name,
            manifest,
            cipher,
        } = snapshot;
        let mut size = 0;
        for n in 0..manifest.parts {
            let context = || format!("reading part {n} of snapshot {name}");
            let sealed = self
                .storage
                .get(&key(name, &part_name(n))?)
                .await
                .wrap_err_with(context)?;
            let plain = cipher
                .open(SnapshotPart::Data(n), &sealed)
                .wrap_err_with(context)?;
            size += plain.len() as u64;
            out.write_all(&plain).await?;
        }
        ensure!(
            size == manifest.size,
            "snapshot {name} holds {size} bytes, not the {} its manifest says",
            manifest.size
        );
        out.flush().await?;
        Ok(())
    }

    /// Delete a snapshot, its manifest first.
    pub(super) async fn remove(&self, snapshot: &Found) -> Result<()> {
        let (manifest, parts): (Vec<_>, Vec<_>) = snapshot
            .objects
            .iter()
            .partition(|object| object.as_str().ends_with(MANIFEST));
        for object in manifest.into_iter().chain(parts) {
            self.storage
                .delete(object)
                .await
                .wrap_err_with(|| format!("deleting snapshot {}", snapshot.name))?;
        }
        Ok(())
    }
}

fn part_name(n: u32) -> String {
    format!("part-{n:05}")
}

fn key(name: &str, object: &str) -> Result<StorageKey> {
    Ok(StorageKey::new(format!(
        "{SNAPSHOT_PREFIX}{name}/{object}"
    ))?)
}
