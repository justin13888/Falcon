//! Clip export (adr/0042): a camera's footage over a time range as one
//! progressive MP4.
//!
//! An export is two passes over the stored fragments. The scan
//! ([`Exporter::scan`]) reads each fragment overlapping the range once and
//! keeps only its sample table, laying the file out ([`remux`]). The
//! download ([`Clip::read`]) reads the fragments again and copies their
//! sample bytes into place. Nothing is written to disk, and any byte range
//! of the file can be read on its own, so a download answers `Range`.
//!
//! A timelapse (adr/0071) is laid out the same way from the keyframes alone.
//!
//! [`ExportQueue`] runs long scans one at a time behind a bounded queue.

mod queue;
mod remux;

use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use falcon_core::{CameraId, ClipBody, ClipRange, PortError, RecordingId, Timelapse};
use falcon_db::{ChunkRepo, ChunkState, RecordingRepo, Segment, SegmentRepo, SegmentWindow};
use falcon_storage::{ChunkStore, FragmentRange, StorageError, StorageKey};
use jiff::SignedDuration;
use metrics::counter;
use tracing::warn;

pub use queue::{ExportQueue, QueueLimits};
pub use remux::{FragmentError, FragmentSample, fragment_samples};

use crate::error::LiveError;
use remux::{ClipBuilder, ClipLayout, Init};

/// How far before `from` a fragment overlapping it may start. A segment is
/// force-cut at four times its 2 s target (`MAX_SEGMENT_OVERRUN_FACTOR` in
/// hls.rs), so 30 s is ample.
const LOOKBACK: SignedDuration = SignedDuration::from_secs(30);

/// Rows read per page of the fragment index.
const PAGE: u32 = 4096;

/// One stored fragment a clip's bytes are copied from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FragmentRef {
    key: StorageKey,
    camera: CameraId,
    range: FragmentRange,
}

impl FragmentRef {
    fn of(row: &Segment) -> Result<Self, StorageError> {
        Ok(Self {
            key: StorageKey::new(row.storage_key.clone())?,
            camera: row.camera_id,
            range: FragmentRange {
                offset: row.byte_offset,
                len: row.size_bytes,
            },
        })
    }
}

/// Reads a camera's stored footage for export.
#[derive(Clone)]
pub struct Exporter {
    media: Arc<ChunkStore>,
    chunks: Arc<dyn ChunkRepo>,
    segments: Arc<dyn SegmentRepo>,
    recordings: Arc<dyn RecordingRepo>,
}

impl std::fmt::Debug for Exporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exporter")
            .field("media", &self.media)
            .finish_non_exhaustive()
    }
}

/// What a scan reports as it goes: fragments read, of how many.
pub(crate) type Progress<'a> = &'a (dyn Fn(u64, u64) + Send + Sync);

impl Exporter {
    #[must_use]
    pub fn new(
        media: Arc<ChunkStore>,
        chunks: Arc<dyn ChunkRepo>,
        segments: Arc<dyn SegmentRepo>,
        recordings: Arc<dyn RecordingRepo>,
    ) -> Self {
        Self {
            media,
            chunks,
            segments,
            recordings,
        }
    }

    /// The fragments overlapping `range`, in media order: by recording,
    /// whose ids sort by time, then by sequence.
    async fn fragments(&self, range: ClipRange) -> Result<Vec<Segment>, LiveError> {
        let window = SegmentWindow {
            from: range.from.checked_sub(LOOKBACK).unwrap_or(range.from),
            to: range.to,
        };
        let mut rows = Vec::new();
        let mut offset = 0u32;
        loop {
            let page = self
                .segments
                .list_for_camera_in_window(range.camera_id, window, PAGE, offset)
                .await?;
            let full = page.len() == PAGE as usize;
            rows.extend(page);
            if !full {
                break;
            }
            offset = offset.saturating_add(PAGE);
        }
        rows.retain(|s| fragment_end(s) > range.from);
        rows.sort_by_key(|s| (s.recording_id, s.sequence));
        Ok(rows)
    }

    async fn init(
        &self,
        recording: RecordingId,
        camera: CameraId,
    ) -> Result<Option<Init>, LiveError> {
        let Some(key) = self
            .recordings
            .get(recording)
            .await?
            .and_then(|r| r.init_storage_key)
        else {
            return Ok(None);
        };
        let key = StorageKey::new(key)?;
        let bytes = match self.media.get_object(&key, camera).await {
            Ok(b) => b,
            Err(StorageError::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(Init::parse(&bytes).ok())
    }

    /// A fragment's bytes, or `None` when retention deleted it.
    ///
    /// # Errors
    ///
    /// [`LiveError::StillRecording`] when it is in another server's spool.
    async fn read(&self, fragment: &FragmentRef) -> Result<Option<Bytes>, LiveError> {
        // Twice: a chunk may be sealed, and so stored, between a look for its
        // bytes and one at its row.
        for _ in 0..2 {
            let read = self
                .media
                .read_fragment(&fragment.key, fragment.camera, fragment.range)
                .await;
            match read {
                Ok(bytes) => return Ok(Some(bytes)),
                Err(StorageError::NotFound { .. }) => {}
                Err(e) => return Err(e.into()),
            }
            match self.chunks.get(fragment.key.as_str()).await? {
                None => return Ok(None),
                Some(chunk) if chunk.state == ChunkState::Open => {
                    return Err(LiveError::StillRecording);
                }
                Some(_) => {}
            }
        }
        Ok(None)
    }

    /// Fail when `newest`, the last fragment of a range, is another server's
    /// to read. Only the end of a camera's footage can be, and finding out
    /// first spares reading all before it.
    async fn check_end(&self, newest: &Segment) -> Result<(), LiveError> {
        let chunk = self.chunks.get(&newest.storage_key).await?;
        if chunk.is_some_and(|chunk| chunk.state == ChunkState::Open) {
            self.read(&FragmentRef::of(newest)?).await?;
        }
        Ok(())
    }

    /// Scan `range` and lay its clip, or its `timelapse`, out. `None` when the range holds no
    /// footage, or `cancelled` was set before the scan ended.
    ///
    /// A recording whose init segment is missing or unreadable, and a
    /// fragment deleted by retention or not parseable, are skipped and
    /// counted; any other read failure fails the scan, a fragment only
    /// another server can read yet included.
    pub(crate) async fn scan(
        &self,
        range: ClipRange,
        timelapse: Option<Timelapse>,
        progress: Progress<'_>,
        cancelled: &AtomicBool,
    ) -> Result<Option<Clip>, LiveError> {
        let rows = self.fragments(range).await?;
        let total = rows.len() as u64;
        progress(0, total);
        if let Some(newest) = rows.last() {
            self.check_end(newest).await?;
        }
        let mut builder = ClipBuilder::new(timelapse);
        let mut fragments: Vec<FragmentRef> = Vec::new();
        let mut current: Option<(RecordingId, bool)> = None;
        let mut hasher = DefaultHasher::new();
        for (scanned, row) in (1u64..).zip(&rows) {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if current.map(|(r, _)| r) != Some(row.recording_id) {
                let init = self.init(row.recording_id, row.camera_id).await?;
                if let Some(init) = &init {
                    builder.begin_recording(init);
                } else {
                    warn!(recording_id = %row.recording_id, "export skips a recording with no readable init segment");
                    counter!("falcon_export_skipped_total", "reason" => "init").increment(1);
                }
                current = Some((row.recording_id, init.is_some()));
            }
            if current.is_some_and(|(_, ok)| ok) {
                let fragment = FragmentRef::of(row)?;
                match self.read(&fragment).await? {
                    Some(bytes) => match builder.add_fragment(fragments.len(), &bytes) {
                        Ok(()) => {
                            fragment.key.as_str().hash(&mut hasher);
                            fragment.range.offset.hash(&mut hasher);
                            fragment.range.len.hash(&mut hasher);
                            fragments.push(fragment);
                        }
                        Err(e) => {
                            warn!(segment_id = %row.id, error = %e, "export skips an unreadable fragment");
                            counter!("falcon_export_skipped_total", "reason" => "malformed")
                                .increment(1);
                        }
                    },
                    None => {
                        counter!("falcon_export_skipped_total", "reason" => "deleted").increment(1);
                    }
                }
            }
            progress(scanned, total);
        }
        let created = rows.first().map_or(range.from, |r| r.started_at);
        let Some(layout) = builder.finish(created) else {
            return Ok(None);
        };
        // Two speeds can lay out equal headers over different keyframes.
        timelapse.hash(&mut hasher);
        layout.header.hash(&mut hasher);
        Ok(Some(Clip::open(Arc::new(ClipFile {
            etag: format!("{:016x}", hasher.finish()),
            filename: filename(range, timelapse),
            layout,
            fragments,
            media: Arc::clone(&self.media),
        }))))
    }
}

/// Wall-clock end of a fragment: `started_at + duration_seconds`, or its
/// start when the duration is corrupt.
fn fragment_end(s: &Segment) -> jiff::Timestamp {
    SignedDuration::try_from_secs_f64(s.duration_seconds)
        .ok()
        .and_then(|d| s.started_at.checked_add(d).ok())
        .unwrap_or(s.started_at)
}

/// `falcon-<camera>-<from>-<to>.mp4`, the times in UTC to the second;
/// `-timelapse.mp4` for a timelapse.
fn filename(range: ClipRange, timelapse: Option<Timelapse>) -> String {
    let fmt = |t: jiff::Timestamp| t.strftime("%Y%m%dT%H%M%SZ").to_string();
    format!(
        "falcon-{}-{}-{}{}.mp4",
        range.camera_id,
        fmt(range.from),
        fmt(range.to),
        if timelapse.is_some() {
            "-timelapse"
        } else {
            ""
        }
    )
}

/// A scan's result: the laid-out file and where its sample bytes are. It
/// holds no sample bytes, so a finished job keeps only this.
pub(crate) struct ClipFile {
    layout: ClipLayout,
    fragments: Vec<FragmentRef>,
    media: Arc<ChunkStore>,
    etag: String,
    filename: String,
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
    file: Arc<ClipFile>,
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

    async fn fragment(&self, index: usize) -> Result<Bytes, LiveError> {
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

#[cfg(test)]
mod tests;
