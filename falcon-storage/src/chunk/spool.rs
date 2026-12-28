//! The local spool: where a chunk accumulates while it is open.
//!
//! An open chunk lives here, one file per chunk named by its storage key,
//! until it is sealed and uploaded whole (adr/0036). Appends are never
//! fsynced: the durable copy is the uploaded object, and a crash that loses
//! the spool's page cache is reconciled against the fragment index on the
//! next boot ([`ChunkStore::recover`](super::ChunkStore::recover)).

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;

use crate::storage::StorageKey;

type Entries = HashMap<String, Vec<u8>>;

/// A spool in memory, and how many bytes it takes in all.
struct Memory {
    entries: Mutex<Entries>,
    room: Arc<AtomicU64>,
}

/// Every critical section below leaves the map consistent, so a panic in
/// another holder does not make it unusable.
fn lock(memory: &Memory) -> MutexGuard<'_, Entries> {
    memory
        .entries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The subdirectory of the configured spool directory that the spool owns.
/// Entries live only here and recovery's listing walks only here, so a spool
/// directory shared with anything else (the database, a storage root, the
/// key file) never has those files listed, let alone removed.
pub const OWNED_SUBDIR: &str = "open-chunks";

/// Where open chunks accumulate: a directory on local disk, or memory for
/// the in-process backend and tests.
#[derive(Clone)]
pub struct Spool {
    inner: SpoolInner,
}

#[derive(Clone)]
enum SpoolInner {
    Dir(Arc<PathBuf>),
    Memory(Arc<Memory>),
}

impl std::fmt::Debug for Spool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            SpoolInner::Dir(root) => f.debug_tuple("Spool::Dir").field(root).finish(),
            SpoolInner::Memory(_) => f.write_str("Spool::Memory"),
        }
    }
}

impl Spool {
    /// A spool under `root`, created on first append. A chunk keyed
    /// `a/b/c.chunk` is the file `root/open-chunks/a/b/c.chunk`
    /// ([`OWNED_SUBDIR`]).
    #[must_use]
    pub fn dir(root: impl Into<PathBuf>) -> Self {
        Self {
            inner: SpoolInner::Dir(Arc::new(root.into().join(OWNED_SUBDIR))),
        }
    }

    /// The file holding `key`'s entry, for a directory spool; `None` for a
    /// memory spool.
    #[must_use]
    pub fn entry_path(&self, key: &StorageKey) -> Option<PathBuf> {
        match &self.inner {
            SpoolInner::Dir(root) => Some(Self::path(root, key)),
            SpoolInner::Memory(_) => None,
        }
    }

    /// A spool held in memory: nothing survives the process, so there is
    /// never anything to recover.
    #[must_use]
    pub fn memory() -> Self {
        Self::memory_with_room(Arc::new(AtomicU64::new(u64::MAX)))
    }

    /// A spool in memory that is full at `room` bytes, for tests of a full
    /// disk.
    #[must_use]
    pub fn memory_with_room(room: Arc<AtomicU64>) -> Self {
        let entries = Mutex::default();
        Self {
            inner: SpoolInner::Memory(Arc::new(Memory { entries, room })),
        }
    }

    /// The file a key names under a directory spool. [`StorageKey`] refuses
    /// absolute paths and `..`, so the path stays under `root`.
    fn path(root: &Path, key: &StorageKey) -> PathBuf {
        root.join(key.as_str())
    }

    /// Create an empty entry for `key`. One that exists is left as it is and
    /// refused with `AlreadyExists`: its bytes may be all there is of a chunk.
    pub(crate) async fn create(&self, key: &StorageKey) -> io::Result<()> {
        match &self.inner {
            SpoolInner::Dir(root) => {
                let path = Self::path(root, key);
                blocking(move || {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::File::create_new(&path).map(drop)
                })
                .await
            }
            SpoolInner::Memory(map) => match lock(map).entry(key.as_str().to_string()) {
                Entry::Occupied(_) => Err(io::ErrorKind::AlreadyExists.into()),
                Entry::Vacant(free) => {
                    free.insert(Vec::new());
                    Ok(())
                }
            },
        }
    }

    /// The entry's length in bytes, or `None` when there is no entry.
    pub(crate) async fn len(&self, key: &StorageKey) -> io::Result<Option<u64>> {
        match &self.inner {
            SpoolInner::Dir(root) => {
                let path = Self::path(root, key);
                blocking(move || match std::fs::metadata(&path) {
                    Ok(meta) => Ok(Some(meta.len())),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e),
                })
                .await
            }
            SpoolInner::Memory(map) => Ok(lock(map).get(key.as_str()).map(|v| v.len() as u64)),
        }
    }

    /// Append `bytes` at `offset`, which must be the entry's current length.
    ///
    /// A write that fails part-way is cut back to `offset`, so the entry
    /// never holds the head of a fragment no index row names.
    pub(crate) async fn append(
        &self,
        key: &StorageKey,
        offset: u64,
        bytes: Bytes,
    ) -> io::Result<()> {
        match &self.inner {
            SpoolInner::Dir(root) => {
                let path = Self::path(root, key);
                blocking(move || {
                    let mut file = std::fs::OpenOptions::new().write(true).open(&path)?;
                    let len = file.metadata()?.len();
                    if len != offset {
                        return Err(io::Error::other(format!(
                            "spool entry {} is {len} bytes, expected {offset}",
                            path.display()
                        )));
                    }
                    file.seek(SeekFrom::Start(offset))?;
                    if let Err(e) = file.write_all(&bytes) {
                        let _ = file.set_len(offset);
                        return Err(e);
                    }
                    Ok(())
                })
                .await
            }
            SpoolInner::Memory(memory) => {
                let mut map = lock(memory);
                let held: usize = map.values().map(Vec::len).sum();
                let entry = map
                    .get_mut(key.as_str())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
                if (held + bytes.len()) as u64 > memory.room.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                if entry.len() as u64 != offset {
                    return Err(io::Error::other(format!(
                        "spool entry {key} is {} bytes, expected {offset}",
                        entry.len()
                    )));
                }
                entry.extend_from_slice(&bytes);
                Ok(())
            }
        }
    }

    /// `len` bytes at `offset`, `None` when there is no entry, and
    /// `UnexpectedEof` when the range runs past the end of the entry.
    pub(crate) async fn read_range(
        &self,
        key: &StorageKey,
        offset: u64,
        len: u64,
    ) -> io::Result<Option<Bytes>> {
        let size = usize::try_from(len).map_err(io::Error::other)?;
        match &self.inner {
            SpoolInner::Dir(root) => {
                let path = Self::path(root, key);
                blocking(move || {
                    let mut file = match std::fs::File::open(&path) {
                        Ok(file) => file,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                        Err(e) => return Err(e),
                    };
                    file.seek(SeekFrom::Start(offset))?;
                    let mut buf = vec![0u8; size];
                    file.read_exact(&mut buf)?;
                    Ok(Some(Bytes::from(buf)))
                })
                .await
            }
            SpoolInner::Memory(map) => {
                let map = lock(map);
                let Some(entry) = map.get(key.as_str()) else {
                    return Ok(None);
                };
                let start = usize::try_from(offset).map_err(io::Error::other)?;
                start
                    .checked_add(size)
                    .and_then(|end| entry.get(start..end))
                    .map(|slice| Some(Bytes::copy_from_slice(slice)))
                    .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))
            }
        }
    }

    /// The whole entry, or `None` when there is none.
    pub(crate) async fn read_all(&self, key: &StorageKey) -> io::Result<Option<Bytes>> {
        match &self.inner {
            SpoolInner::Dir(root) => {
                let path = Self::path(root, key);
                blocking(move || match std::fs::read(&path) {
                    Ok(bytes) => Ok(Some(Bytes::from(bytes))),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e),
                })
                .await
            }
            SpoolInner::Memory(map) => Ok(lock(map)
                .get(key.as_str())
                .map(|v| Bytes::copy_from_slice(v))),
        }
    }

    /// Cut the entry to `len` bytes.
    pub(crate) async fn truncate(&self, key: &StorageKey, len: u64) -> io::Result<()> {
        match &self.inner {
            SpoolInner::Dir(root) => {
                let path = Self::path(root, key);
                blocking(move || {
                    let file = std::fs::OpenOptions::new().write(true).open(&path)?;
                    file.set_len(len)?;
                    // Recovery runs once per crashed chunk, and the cut must
                    // reach the disk before the chunk is uploaded from it.
                    file.sync_all()
                })
                .await
            }
            SpoolInner::Memory(map) => {
                let mut map = lock(map);
                let entry = map
                    .get_mut(key.as_str())
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
                entry.truncate(usize::try_from(len).map_err(io::Error::other)?);
                Ok(())
            }
        }
    }

    /// Remove the entry. Removing an absent entry is not an error.
    pub(crate) async fn remove(&self, key: &StorageKey) -> io::Result<()> {
        match &self.inner {
            SpoolInner::Dir(root) => {
                let path = Self::path(root, key);
                blocking(move || match std::fs::remove_file(&path) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e),
                })
                .await
            }
            SpoolInner::Memory(map) => {
                lock(map).remove(key.as_str());
                Ok(())
            }
        }
    }

    /// Every entry's key, sorted. Recovery uses it to find spool files no
    /// open chunk names. A directory spool lists only its [`OWNED_SUBDIR`].
    pub(crate) async fn keys(&self) -> io::Result<Vec<StorageKey>> {
        let mut keys = match &self.inner {
            SpoolInner::Dir(root) => {
                let root = root.as_ref().clone();
                blocking(move || {
                    let mut out = Vec::new();
                    walk(&root, &root, &mut out)?;
                    Ok(out)
                })
                .await?
            }
            SpoolInner::Memory(map) => lock(map)
                .keys()
                .filter_map(|k| StorageKey::new(k.clone()).ok())
                .collect(),
        };
        keys.sort();
        Ok(keys)
    }
}

/// Collect the files under `dir` as keys relative to `root`. A missing root
/// is an empty spool; a name that is not valid UTF-8 or not a valid key is
/// not one this store wrote, and is skipped.
fn walk(root: &Path, dir: &Path, out: &mut Vec<StorageKey>) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk(root, &path, out)?;
            continue;
        }
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        let Some(relative) = relative.to_str() else {
            continue;
        };
        let relative = relative.replace(std::path::MAIN_SEPARATOR, "/");
        if let Ok(key) = StorageKey::new(relative) {
            out.push(key);
        }
    }
    Ok(())
}

/// Run blocking file IO off the async workers: a dying disk is exactly when
/// it stalls.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|join| io::Error::other(format!("spool task failed: {join}")))?
}
