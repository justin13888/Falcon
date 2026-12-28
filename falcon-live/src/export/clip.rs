//! A finished export, and reading it back.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use falcon_core::{ClipBody, ClipRange, PortError, Timelapse};
use falcon_storage::{ChunkStore, StorageError};

use super::FragmentRef;
use super::manifest::{FileHash, ManifestFile, Span, Statement};
use super::remux::ClipLayout;
use crate::error::LiveError;

/// A scan's result: the laid-out file and where its sample bytes are. It
/// holds no sample bytes, so a finished job keeps only this.
pub(crate) struct ClipFile {
    pub(super) layout: ClipLayout,
    pub(super) fragments: Vec<FragmentRef>,
    /// When that footage is from, in the file's order.
    pub(super) footage: Vec<Span>,
    pub(super) media: Arc<ChunkStore>,
    pub(super) etag: String,
    pub(super) filename: String,
}

impl std::fmt::Debug for ClipFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipFile")
            .field("len", &self.layout.len)
            .field("fragments", &self.fragments.len())
            .field("etag", &self.etag)
            .finish_non_exhaustive()
    }
}

/// One reader of a laid-out clip: one download. Its sample bytes are read
/// from storage on demand, and the last fragment read is kept until the
/// reader is dropped, when the download ends.
pub struct Clip {
    pub(super) file: Arc<ClipFile>,
    /// The last fragment read, since a download asks for one fragment's
    /// bytes in many consecutive spans.
    cache: parking_lot::Mutex<Option<(usize, Bytes)>>,
}

impl std::fmt::Debug for Clip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Clip")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

impl Clip {
    /// A new reader of `file`, with nothing cached.
    pub(crate) fn open(file: Arc<ClipFile>) -> Self {
        Self {
            file,
            cache: parking_lot::Mutex::new(None),
        }
    }

    /// The laid-out file this reads, to open further readers of.
    pub(crate) fn file(&self) -> &Arc<ClipFile> {
        &self.file
    }

    #[must_use]
    pub fn len(&self) -> u64 {
        self.file.layout.len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.file.layout.len == 0
    }

    pub(super) async fn fragment(&self, index: usize) -> Result<Bytes, LiveError> {
        if let Some((cached, bytes)) = self.cache.lock().as_ref()
            && *cached == index
        {
            return Ok(bytes.clone());
        }
        let fragment = self
            .file
            .fragments
            .get(index)
            .ok_or(LiveError::ClipChanged)?;
        let bytes = self
            .file
            .media
            .read_fragment(&fragment.key, fragment.camera, fragment.range)
            .await
            .map_err(|e| match e {
                StorageError::NotFound { .. } => LiveError::ClipChanged,
                e => LiveError::Storage(e),
            })?;
        *self.cache.lock() = Some((index, bytes.clone()));
        Ok(bytes)
    }

    /// Bytes `first..=last` of the file, or a prefix of them: at most up to
    /// the end of the header or of the chunk `first` falls in.
    ///
    /// # Errors
    ///
    /// [`LiveError::ClipChanged`] when the footage was deleted or changed
    /// since the scan; a storage error when it could not be read.
    pub async fn read(&self, first: u64, last: u64) -> Result<Bytes, LiveError> {
        let layout = &self.file.layout;
        if first > last || last >= layout.len {
            return Err(LiveError::ClipChanged);
        }
        let header = &layout.header;
        if let Ok(at) = usize::try_from(first)
            && at < header.len()
        {
            let end = usize::try_from(last).map_or(header.len(), |l| (l + 1).min(header.len()));
            return Ok(header.slice(at..end));
        }
        let (index, into) = layout.chunk_at(first).ok_or(LiveError::ClipChanged)?;
        let chunk = *layout.chunks.get(index).ok_or(LiveError::ClipChanged)?;
        let bytes = self.fragment(chunk.fragment).await?;
        let want = (last - first + 1).min(chunk.len - into);
        let start = usize::try_from(chunk.offset + into).map_err(|_| LiveError::ClipChanged)?;
        let end =
            usize::try_from(chunk.offset + into + want).map_err(|_| LiveError::ClipChanged)?;
        if end > bytes.len() {
            return Err(LiveError::ClipChanged);
        }
        Ok(bytes.slice(start..end))
    }

    /// What the file is and holds, by reading all of it. `None` when
    /// `cancelled` was set before the end.
    pub(super) async fn statement(
        &self,
        range: ClipRange,
        timelapse: Option<Timelapse>,
        cancelled: &AtomicBool,
    ) -> Result<Option<Statement>, LiveError> {
        let size_bytes = self.len();
        let mut hash = FileHash::new();
        let mut at = 0;
        while at < size_bytes {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let bytes = Self::read(self, at, size_bytes - 1).await?;
            if bytes.is_empty() {
                return Err(LiveError::ClipChanged);
            }
            hash.update(&bytes);
            at += bytes.len() as u64;
        }
        Ok(Some(Statement {
            file: ManifestFile {
                name: self.file.filename.clone(),
                size_bytes,
                sha256: hash.finish(),
            },
            range,
            timelapse,
            footage: self.file.footage.clone(),
        }))
    }
}

#[async_trait::async_trait]
impl ClipBody for Clip {
    fn len(&self) -> u64 {
        self.file.layout.len
    }

    fn etag(&self) -> &str {
        &self.file.etag
    }

    fn filename(&self) -> &str {
        &self.file.filename
    }

    async fn read(&self, first: u64, last: u64) -> Result<Bytes, PortError> {
        Clip::read(self, first, last).await.map_err(PortError::new)
    }
}
