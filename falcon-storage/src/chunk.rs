//! Chunked recording storage (adr/0036).
//!
//! A camera's footage is written as **chunks**: objects of about a minute,
//! each the concatenation of about thirty fMP4 **fragments** of about two
//! seconds. A chunk accumulates in the local [`Spool`] while it is open, is
//! uploaded whole when it is sealed, and is deleted whole by retention. The
//! database's fragment index records each fragment's [`FragmentRange`]
//! inside its chunk, so one fragment is read without reading its chunk.
//!
//! With encryption on, every fragment is sealed on its own under its
//! camera's data key of the day (adr/0052), with the chunk key and the
//! fragment's offset as associated data: a fragment opens alone, a fragment
//! moved to another chunk or offset does not open, and a reader names the
//! camera it reads for, so another camera's fragment is refused. Small
//! whole objects (a recording's init segment) are sealed whole through
//! [`ChunkStore::put_object`].
//!
//! A sealed chunk ends with an index of its own fragments ([`ChunkStore::append_index`],
//! adr/0087), so a database restored from before it was recorded can take it
//! in. Its fragments are read without it.
//!
//! A crash can leave an open chunk whose spool entry and index disagree.
//! [`ChunkStore::recover`] reconciles them: the fragments that lie wholly
//! inside the bytes that survived are kept, and the rest are cut.

mod claim;
mod index;
mod recovery;
mod spool;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use bytes::Bytes;
use falcon_core::{CameraId, RecordingId};
use tracing::{debug, instrument};

pub use claim::{ChunkClaim, RecordingClaim};
pub use spool::{OWNED_SUBDIR as SPOOL_SUBDIR, Spool};

use crate::encrypted::object_aad;
use crate::encryption::{Envelope, KeyScope};
use crate::error::{BackendError, StorageError};
use crate::identity::StoreIdentities;
use crate::storage::{ContentType, Storage, StorageKey};

pub use recovery::{Recovered, RecoverySource, surviving_prefix};

/// Where one fragment's stored bytes lie inside its chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct FragmentRange {
    /// Byte offset of the fragment's first stored byte.
    pub offset: u64,
    /// Stored length: the fragment's bytes, plus the seal's header and tag
    /// ([`crate::ENVELOPE_OVERHEAD`]) when encryption is on.
    pub len: u64,
}

impl FragmentRange {
    /// One past the fragment's last byte.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.len)
    }
}

/// The chunk-aware media store: chunks through the spool and the backend,
/// and small whole objects through the backend.
#[derive(Clone)]
pub struct ChunkStore {
    /// The backend as configured, holding chunks and objects as written.
    raw: Arc<dyn Storage>,
    spool: Spool,
    encryption: Option<Arc<Envelope>>,
    /// Shared by every clone, so a writer's claim is seen by the sweep.
    claims: claim::Claims,
    /// The recordings being made in this process, shared alike.
    recordings: claim::Claims,
    identities: StoreIdentities,
}

impl std::fmt::Debug for ChunkStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkStore")
            .field("backend", &self.raw.name())
            .field("spool", &self.spool)
            .field("encrypted", &self.encryption.is_some())
            .finish()
    }
}

impl ChunkStore {
    /// A store over `storage`, spooling open chunks in `spool`, in plaintext.
    #[must_use]
    pub fn new(storage: Arc<dyn Storage>, spool: Spool) -> Self {
        Self {
            raw: storage,
            spool,
            encryption: None,
            claims: claim::Claims::default(),
            recordings: claim::Claims::default(),
            identities: StoreIdentities::default(),
        }
    }

    /// Claim the open chunk `key` for a writer. Claim before the chunk's
    /// row is written, so no sweep ever sees the row unclaimed while its
    /// writer is still starting. Claims are per process: they say nothing
    /// about a chunk another process writes.
    #[must_use]
    pub fn claim(&self, key: &StorageKey) -> ChunkClaim {
        ChunkClaim(self.claims.claim(key.as_str()))
    }

    /// Whether a writer in this process holds `key`.
    #[must_use]
    pub fn is_claimed(&self, key: &str) -> bool {
        self.claims.is_claimed(key)
    }

    /// Claim the recording `id` for a recorder, before its row is written
    /// and until it is ended, so no sweep ends one that is being made
    /// (adr/0092). An id is claimed once: a row seen unclaimed stays so.
    #[must_use]
    pub fn claim_recording(&self, id: RecordingId) -> RecordingClaim {
        RecordingClaim(self.recordings.claim(&id.to_string()))
    }

    /// Whether a recorder in this process is making the recording `id`.
    #[must_use]
    pub fn is_recording(&self, id: RecordingId) -> bool {
        self.recordings.is_claimed(&id.to_string())
    }

    /// Seal every fragment and whole object with `envelope`.
    #[must_use]
    pub fn with_encryption(mut self, envelope: Arc<Envelope>) -> Self {
        self.encryption = Some(envelope);
        self
    }

    /// Name the stores behind the backend, so recovery can check them.
    #[must_use]
    pub fn with_identities(mut self, identities: StoreIdentities) -> Self {
        self.identities = identities;
        self
    }

    /// The stores behind the backend; none unless named.
    #[must_use]
    pub fn identities(&self) -> &StoreIdentities {
        &self.identities
    }

    /// The backend as configured, for listing and deleting objects.
    #[must_use]
    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.raw
    }

    /// Write `camera`'s small object whole, sealed under the camera's data
    /// key with its storage key as associated data when encryption is on.
    pub async fn put_object(
        &self,
        key: &StorageKey,
        camera: CameraId,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError> {
        let stored = match &self.encryption {
            Some(envelope) => Bytes::from(
                envelope
                    .seal(KeyScope::Camera(camera), &body, &object_aad(key))
                    .await?,
            ),
            None => body,
        };
        self.raw.put(key, stored, content_type).await
    }

    /// Read `camera`'s whole object written by
    /// [`put_object`](Self::put_object).
    pub async fn get_object(
        &self,
        key: &StorageKey,
        camera: CameraId,
    ) -> Result<Bytes, StorageError> {
        let stored = self.raw.get(key).await?;
        match &self.encryption {
            Some(envelope) => Ok(Bytes::from(
                envelope
                    .open(KeyScope::Camera(camera), &stored, &object_aad(key))
                    .await?,
            )),
            None => Ok(stored),
        }
    }

    /// Open a chunk: an empty spool entry that fragments are appended to. A
    /// chunk that is already open is refused and left as it is.
    #[instrument(skip(self), fields(key = %key))]
    pub async fn begin(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.spool.create(key).await.map_err(spool_error)
    }

    /// Append one of `camera`'s fragments to an open chunk and return where
    /// its stored bytes lie. Single writer per chunk: the recorder that
    /// began it.
    #[instrument(skip(self, fragment), fields(key = %key, len = fragment.len()))]
    pub async fn append(
        &self,
        key: &StorageKey,
        camera: CameraId,
        fragment: Bytes,
    ) -> Result<FragmentRange, StorageError> {
        let offset = self
            .spool
            .len(key)
            .await
            .map_err(spool_error)?
            .ok_or_else(|| StorageError::NotFound {
                key: key.as_str().to_string(),
            })?;
        let stored = match &self.encryption {
            Some(envelope) => Bytes::from(
                envelope
                    .seal(
                        KeyScope::Camera(camera),
                        &fragment,
                        &fragment_aad(key, offset),
                    )
                    .await?,
            ),
            None => fragment,
        };
        let len = stored.len() as u64;
        self.spool
            .append(key, offset, stored)
            .await
            .map_err(spool_error)?;
        Ok(FragmentRange { offset, len })
    }

    /// Upload an open chunk whole, then drop its spool entry. Returns the
    /// chunk's size. The backend's write is the one durability point (one
    /// fsync on a filesystem backend) per chunk. A directory spool's entry
    /// is streamed from its file ([`Storage::put_file`]), so a backend that
    /// writes in parts never holds the chunk in memory whole.
    #[instrument(skip(self), fields(key = %key))]
    pub async fn seal(&self, key: &StorageKey) -> Result<u64, StorageError> {
        let not_found = || StorageError::NotFound {
            key: key.as_str().to_string(),
        };
        match self.spool.entry_path(key) {
            Some(path) => {
                if self.spool.len(key).await.map_err(spool_error)?.is_none() {
                    return Err(not_found());
                }
                let content_type = ContentType::octet_stream();
                let size = self.raw.put_file(key, &path, content_type).await?;
                self.uploaded(key, size).await
            }
            None => {
                let body = self
                    .spool
                    .read_all(key)
                    .await
                    .map_err(spool_error)?
                    .ok_or_else(not_found)?;
                self.seal_body(key, body).await
            }
        }
    }

    /// Upload an open chunk as `body`, then drop its spool entry.
    async fn seal_body(&self, key: &StorageKey, body: Bytes) -> Result<u64, StorageError> {
        let size = body.len() as u64;
        self.raw.put(key, body, ContentType::octet_stream()).await?;
        self.uploaded(key, size).await
    }

    async fn uploaded(&self, key: &StorageKey, size: u64) -> Result<u64, StorageError> {
        // The upload is durable; a crash before this removal leaves a spool
        // entry that recovery re-uploads, which is idempotent.
        self.spool.remove(key).await.map_err(spool_error)?;
        debug!(size, "chunk sealed");
        Ok(size)
    }

    /// Read one of `camera`'s fragments, opened. An open chunk is read from
    /// the spool; a sealed one from the backend with a ranged read.
    #[instrument(skip(self), fields(key = %key, offset = range.offset, len = range.len))]
    pub async fn read_fragment(
        &self,
        key: &StorageKey,
        camera: CameraId,
        range: FragmentRange,
    ) -> Result<Bytes, StorageError> {
        let stored = match self.spool.read_range(key, range.offset, range.len).await {
            Ok(Some(bytes)) => bytes,
            // Sealed (or sealed while this read was in flight): the spool
            // entry is only removed once the upload is durable.
            Ok(None) => self.raw.get_range(key, range.offset, range.len).await?,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                let size = self.spool.len(key).await.ok().flatten().unwrap_or(0);
                return Err(StorageError::RangeOutOfBounds {
                    key: key.as_str().to_string(),
                    offset: range.offset,
                    len: range.len,
                    size,
                });
            }
            Err(e) => return Err(spool_error(e)),
        };
        match &self.encryption {
            Some(envelope) => Ok(Bytes::from(
                envelope
                    .open(
                        KeyScope::Camera(camera),
                        &stored,
                        &fragment_aad(key, range.offset),
                    )
                    .await?,
            )),
            None => Ok(stored),
        }
    }

    /// Delete a chunk: its spool entry, if open, and its object, if sealed.
    #[instrument(skip(self), fields(key = %key))]
    pub async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.spool.remove(key).await.map_err(spool_error)?;
        self.raw.delete(key).await
    }

    /// Every chunk the spool holds, open or abandoned.
    pub async fn spooled(&self) -> Result<Vec<StorageKey>, StorageError> {
        self.spool.keys().await.map_err(spool_error)
    }

    /// Drop a spool entry and leave the backend alone: for an entry no open
    /// chunk names, such as one whose removal after a successful seal was
    /// lost to a crash.
    pub async fn discard_spooled(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.spool.remove(key).await.map_err(spool_error)
    }
}

/// A fragment's associated data: its chunk and its place in it. The camera
/// is bound by the data key that seals it, which the reader's camera must
/// own ([`Envelope::open`]).
fn fragment_aad(key: &StorageKey, offset: u64) -> Vec<u8> {
    let mut aad = b"fragment\0".to_vec();
    aad.extend_from_slice(key.as_str().as_bytes());
    aad.push(0);
    aad.extend_from_slice(&offset.to_be_bytes());
    aad
}

fn spool_error(source: std::io::Error) -> StorageError {
    StorageError::Backend {
        backend: "spool".into(),
        source: BackendError::Io(source),
    }
}
