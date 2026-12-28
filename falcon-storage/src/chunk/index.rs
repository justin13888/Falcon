//! The index a sealed chunk carries at its end (adr/0087): what a database
//! that lacks the chunk needs to play it.
//!
//! `[ u32 box size | "free" | index | u32 index length | magic ]`, integers
//! big-endian. The whole is one ISO BMFF `free` box, which players skip, so
//! a plaintext chunk is still a run of whole MP4 boxes; the length and the
//! magic at its end let a reader find it from the object's size alone.
//!
//! With encryption on the index is sealed like a fragment, under its
//! camera's data key with the chunk's key and the index's offset as
//! associated data. The storage layer does not look inside it.

use bytes::Bytes;
use falcon_core::CameraId;
use tracing::{instrument, warn};

use super::{ChunkStore, spool_error};
use crate::encryption::KeyScope;
use crate::error::StorageError;
use crate::storage::StorageKey;

const HEADER_LEN: usize = 8;
const FOOTER_LEN: usize = 12;
const BOX_TYPE: &[u8; 4] = b"free";
const MAGIC: &[u8; 8] = b"FLCNIDX1";
/// Read from a chunk's end at first: more than a minute's index takes.
const TAIL: u64 = 16 * 1024;

/// `index` in its box.
fn frame(index: &[u8]) -> Option<Bytes> {
    let len = u32::try_from(index.len()).ok()?;
    let total = len.checked_add(u32::try_from(HEADER_LEN + FOOTER_LEN).ok()?)?;
    let mut out = Vec::with_capacity(HEADER_LEN + index.len() + FOOTER_LEN);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(BOX_TYPE);
    out.extend_from_slice(index);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(MAGIC);
    Some(Bytes::from(out))
}

/// The length of the box `tail` ends with, if it ends with one.
fn framed_len(tail: &[u8]) -> Option<u64> {
    let (rest, magic) = tail.split_last_chunk::<8>()?;
    let (_, len) = rest.split_last_chunk::<4>()?;
    (magic == MAGIC).then(|| u64::from(u32::from_be_bytes(*len)) + (HEADER_LEN + FOOTER_LEN) as u64)
}

/// The index in `framed`, exactly one box.
fn unframe(framed: &Bytes) -> Option<Bytes> {
    let (size, rest) = framed.split_first_chunk::<4>()?;
    let whole = usize::try_from(u32::from_be_bytes(*size)).ok()? == framed.len();
    let end = framed.len().checked_sub(FOOTER_LEN)?;
    (whole && rest.starts_with(BOX_TYPE) && end >= HEADER_LEN)
        .then(|| framed.slice(HEADER_LEN..end))
}

/// The index's associated data: its chunk and its place in it, under a
/// label no fragment has.
fn index_aad(key: &StorageKey, offset: u64) -> Vec<u8> {
    let mut aad = b"index\0".to_vec();
    aad.extend_from_slice(key.as_str().as_bytes());
    aad.push(0);
    aad.extend_from_slice(&offset.to_be_bytes());
    aad
}

impl ChunkStore {
    /// End `camera`'s open chunk with `index`. Only [`seal`](Self::seal)
    /// may follow. After a crash or a failed upload,
    /// [`recover`](Self::recover) cuts it off again with everything past
    /// the last fragment.
    #[instrument(skip(self, index), fields(key = %key, len = index.len()))]
    pub async fn append_index(
        &self,
        key: &StorageKey,
        camera: CameraId,
        index: Bytes,
    ) -> Result<(), StorageError> {
        let (offset, framed) = self.framed_index(key, camera, index).await?;
        self.spool
            .append(key, offset, framed)
            .await
            .map_err(spool_error)
    }

    /// End `camera`'s open chunk with `index` and [`seal`](Self::seal) it.
    ///
    /// A spool that has no room for the index does not stop this: the chunk
    /// is then uploaded from memory, since only that makes room again.
    #[instrument(skip(self, index), fields(key = %key, len = index.len()))]
    pub async fn seal_with_index(
        &self,
        key: &StorageKey,
        camera: CameraId,
        index: Bytes,
    ) -> Result<u64, StorageError> {
        let (offset, framed) = self.framed_index(key, camera, index).await?;
        let Err(refused) = self.spool.append(key, offset, framed.clone()).await else {
            return self.seal(key).await;
        };
        let spooled = self.spool.read_all(key).await.map_err(spool_error)?;
        let Some(chunk) = spooled.filter(|chunk| chunk.len() as u64 == offset) else {
            return Err(spool_error(refused));
        };
        warn!(error = %refused, "the spool does not take a chunk's index; sealing from memory");
        let body = Bytes::from([chunk, framed].concat());
        self.seal_body(key, body).await
    }

    /// `index` as `camera`'s open chunk `key` holds it, and where.
    async fn framed_index(
        &self,
        key: &StorageKey,
        camera: CameraId,
        index: Bytes,
    ) -> Result<(u64, Bytes), StorageError> {
        let offset = self
            .spool
            .len(key)
            .await
            .map_err(spool_error)?
            .ok_or_else(|| StorageError::NotFound {
                key: key.as_str().to_string(),
            })?;
        let stored = match &self.encryption {
            Some(envelope) => {
                let aad = index_aad(key, offset);
                let scope = KeyScope::Camera(camera);
                Bytes::from(envelope.seal(scope, &index, &aad).await?)
            }
            None => index,
        };
        let framed = frame(&stored)
            .ok_or_else(|| spool_error(std::io::Error::other("a chunk's index is over 4 GiB")))?;
        Ok((offset, framed))
    }

    /// The index `camera`'s sealed chunk of `size` bytes ends with, opened.
    /// `None` when it has none, as one sealed before adr/0087.
    #[instrument(skip(self), fields(key = %key, size))]
    pub async fn read_index(
        &self,
        key: &StorageKey,
        camera: CameraId,
        size: u64,
    ) -> Result<Option<Bytes>, StorageError> {
        let from = size.saturating_sub(TAIL);
        let mut tail = self.raw.get_range(key, from, size - from).await?;
        let Some(offset) = framed_len(&tail).and_then(|len| size.checked_sub(len)) else {
            return Ok(None);
        };
        if offset < from {
            tail = self.raw.get_range(key, offset, size - offset).await?;
        } else if let Ok(start) = usize::try_from(offset - from) {
            tail = tail.slice(start..);
        }
        let Some(stored) = unframe(&tail) else {
            return Ok(None);
        };
        Ok(Some(match &self.encryption {
            Some(envelope) => {
                let aad = index_aad(key, offset);
                let scope = KeyScope::Camera(camera);
                Bytes::from(envelope.open(scope, &stored, &aad).await?)
            }
            None => stored,
        }))
    }
}
