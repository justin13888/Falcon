//! What survives of a chunk whose writer stopped without sealing it.

use falcon_core::CameraId;
use tracing::instrument;

use super::{ChunkStore, FragmentRange, spool_error};
use crate::error::StorageError;
use crate::storage::StorageKey;

/// Where a recovered chunk's surviving bytes were found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverySource {
    /// The spool entry: the chunk was never uploaded, and must be sealed.
    Spool,
    /// The uploaded object: the crash fell after the upload, before the
    /// chunk was marked sealed.
    Stored,
    /// Neither: nothing of the chunk survived.
    Missing,
}

/// What [`ChunkStore::recover`] kept of an open chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovered {
    /// How many fragments, from the front of the index, survived whole.
    /// The rest of the index must be deleted.
    pub kept: usize,
    /// The chunk's size after recovery, in bytes.
    pub size: u64,
    pub source: RecoverySource,
}

/// How many fragments at the front of `index` lie wholly inside the first
/// `len` bytes of their chunk.
///
/// `index` is in offset order. A fragment that overlaps the one before it,
/// or that runs past `len`, ends the surviving prefix: everything from it on
/// names bytes that were never durably written.
#[must_use]
pub fn surviving_prefix(index: &[FragmentRange], len: u64) -> usize {
    let mut previous_end = 0u64;
    index
        .iter()
        .take_while(|range| {
            let whole = range.offset >= previous_end && range.end() <= len;
            previous_end = range.end();
            whole
        })
        .count()
}

impl ChunkStore {
    /// Reconcile a chunk left open by a crash with its fragment index.
    ///
    /// The bytes that survived are the spool entry when there is one, and
    /// otherwise the uploaded object. The fragments that lie wholly inside
    /// them are kept ([`surviving_prefix`]); with encryption on, a kept
    /// fragment must also open, so bytes the crash left unwritten (a hole
    /// the filesystem reads back as zeros) end the prefix too. A spool entry
    /// is cut to the end of the last kept fragment. Nothing is uploaded and
    /// no index row is deleted: the caller does both.
    #[instrument(skip(self, index), fields(key = %key, indexed = index.len()))]
    pub async fn recover(
        &self,
        key: &StorageKey,
        camera: CameraId,
        index: &[FragmentRange],
    ) -> Result<Recovered, StorageError> {
        if let Some(len) = self.spool.len(key).await.map_err(spool_error)? {
            let mut kept = surviving_prefix(index, len);
            if self.encryption.is_some() {
                kept = self
                    .opening_prefix(key, camera, index.get(..kept).unwrap_or_default())
                    .await;
            }
            let size = kept
                .checked_sub(1)
                .and_then(|last| index.get(last))
                .map_or(0, FragmentRange::end);
            self.spool.truncate(key, size).await.map_err(spool_error)?;
            return Ok(Recovered {
                kept,
                size,
                source: RecoverySource::Spool,
            });
        }
        match self.raw.head(key).await? {
            Some(meta) => Ok(Recovered {
                kept: surviving_prefix(index, meta.size),
                size: meta.size,
                source: RecoverySource::Stored,
            }),
            None => Ok(Recovered {
                kept: 0,
                size: 0,
                source: RecoverySource::Missing,
            }),
        }
    }

    /// How many of `index`'s fragments, from the front, open.
    async fn opening_prefix(
        &self,
        key: &StorageKey,
        camera: CameraId,
        index: &[FragmentRange],
    ) -> usize {
        let mut kept = 0;
        for range in index {
            if self.read_fragment(key, camera, *range).await.is_err() {
                break;
            }
            kept += 1;
        }
        kept
    }
}
