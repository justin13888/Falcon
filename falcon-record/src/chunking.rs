//! The recorder's chunk writer (adr/0036): each finished segment is one
//! fragment appended to the camera's open chunk, and the chunk is sealed
//! (uploaded whole) once it holds `chunk_duration` of media.
//!
//! A chunk is opened by its empty spool entry, then its row (adr/0091).
//! Order per fragment: bytes into the spool, then the fragment's index row,
//! then (when the chunk is full) the chunk's own index (adr/0087), the
//! upload and the `sealed` mark. Every
//! crash point between them is one that boot recovery reconciles
//! ([`crate::recover_open_chunks`]).

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use falcon_core::{CameraId, RecordingId};
use falcon_db::{Chunk, ChunkRepo, ChunkState};
use falcon_storage::{ChunkClaim, ChunkStore, FragmentRange, StorageKey};
use jiff::{SignedDuration, Timestamp};
use metrics::{counter, histogram};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::chunk_index::seal_indexed;
use crate::error::RecordError;

/// The chunk being appended to.
#[derive(Debug)]
struct OpenChunk {
    key: StorageKey,
    /// Held until the chunk is sealed or this writer gives it up; once it
    /// drops, the runtime sweep ([`crate::retry_unowned_chunks`]) owns the
    /// chunk.
    _claim: ChunkClaim,
    recording_id: RecordingId,
    /// Start of its first fragment, and no other starts earlier.
    started_at: Timestamp,
    /// Media held so far: the sum of its fragments' durations.
    media: Duration,
    /// The latest end of its fragments.
    ended_at: Timestamp,
    /// The motion gate saw motion in one of its fragments (adr/0066).
    motion: bool,
}

impl OpenChunk {
    /// Whether a fragment that starts at `started_at` can go into this
    /// chunk. Holds and retention find footage by the time between a chunk's
    /// start and end, so one goes neither before its start, as when the
    /// clock was set back, nor so far past its end that the chunk would
    /// claim time it has nothing of.
    fn reaches(&self, started_at: Timestamp, target: Duration) -> bool {
        let hole = Duration::try_from(started_at.duration_since(self.ended_at));
        started_at >= self.started_at && hole.unwrap_or_default() <= target
    }
}

/// Where a fragment landed.
#[derive(Debug, Clone)]
pub(crate) struct Appended {
    pub key: String,
    pub range: FragmentRange,
}

/// One camera's chunk writer. The recorder is its only caller, so the lock
/// is never contended; it exists so the recorder's `&self` methods can
/// reach the open chunk.
pub(crate) struct ChunkWriter {
    camera_id: CameraId,
    key_prefix: String,
    target: Duration,
    media: Arc<ChunkStore>,
    chunks: Arc<dyn ChunkRepo>,
    open: Mutex<Option<OpenChunk>>,
}

impl ChunkWriter {
    pub(crate) fn new(
        camera_id: CameraId,
        key_prefix: String,
        target: Duration,
        media: Arc<ChunkStore>,
        chunks: Arc<dyn ChunkRepo>,
    ) -> Self {
        Self {
            camera_id,
            key_prefix,
            target,
            media,
            chunks,
            open: Mutex::new(None),
        }
    }

    /// Append one finished segment to the open chunk, opening one first
    /// when none is open or the open one cannot take it, and is sealed: it
    /// belongs to another recording, whose init segment differs, or the
    /// clock was stepped since ([`OpenChunk::reaches`]).
    pub(crate) async fn append(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        started_at: Timestamp,
        duration: Duration,
        body: Bytes,
        motion: bool,
    ) -> Result<Appended, RecordError> {
        let mut open = self.open.lock().await;
        if open.as_ref().is_some_and(|chunk| {
            chunk.recording_id != recording_id || !chunk.reaches(started_at, self.target)
        }) {
            self.seal_locked(&mut open).await?;
        }
        if open.is_none() {
            *open = Some(self.begin(recording_id, sequence, started_at).await?);
        }
        let chunk = open.as_mut().unwrap_or_else(|| unreachable!());
        let range = self.media.append(&chunk.key, self.camera_id, body).await?;
        chunk.media = chunk.media.saturating_add(duration);
        chunk.motion |= motion;
        // The latest end, not the last: a clock set back by less than the
        // chunk holds leaves them apart.
        let ended_at = started_at
            .checked_add(SignedDuration::try_from(duration).unwrap_or(SignedDuration::ZERO))
            .unwrap_or(started_at);
        chunk.ended_at = chunk.ended_at.max(ended_at);
        Ok(Appended {
            key: chunk.key.as_str().to_string(),
            range,
        })
    }

    /// Seal the open chunk when it holds a full chunk's media. Called once
    /// the fragment just appended is indexed, so the upload never carries a
    /// fragment no row names. Returns whether a chunk was sealed.
    pub(crate) async fn seal_if_full(&self) -> Result<bool, RecordError> {
        let mut open = self.open.lock().await;
        if open
            .as_ref()
            .is_some_and(|chunk| chunk.media >= self.target)
        {
            return self.seal_locked(&mut open).await;
        }
        Ok(false)
    }

    /// Mark motion analysis reported late (adr/0066), from `after` on: the
    /// open chunk in memory, since it is the latest and its seal writes the
    /// mark, and the camera's sealed chunks awaiting their tier that end
    /// after it. Returns how many sealed chunks were marked.
    pub(crate) async fn mark_motion_after(&self, after: Timestamp) -> Result<u64, RecordError> {
        if let Some(chunk) = self.open.lock().await.as_mut() {
            chunk.motion = true;
        }
        Ok(self.chunks.mark_motion_after(self.camera_id, after).await?)
    }

    /// Seal the open chunk, if any: at the end of a recording. Returns
    /// whether there was one.
    pub(crate) async fn seal(&self) -> Result<bool, RecordError> {
        let mut open = self.open.lock().await;
        self.seal_locked(&mut open).await
    }

    /// Open a chunk named after its first segment's sequence, which is
    /// unique within the recording.
    async fn begin(
        &self,
        recording_id: RecordingId,
        sequence: u64,
        started_at: Timestamp,
    ) -> Result<OpenChunk, RecordError> {
        let key = format!(
            "{prefix}/recording-{recording_id}/chunk-{sequence:08}.chunk",
            prefix = self.key_prefix
        );
        let storage_key = StorageKey::new(key.clone()).map_err(RecordError::Storage)?;
        // Claimed before the row exists, so the sweep never takes a chunk
        // whose writer is starting; a failure below drops the claim.
        let claim = self.media.claim(&storage_key);
        // Entry first, still empty: a crash before the row leaves a file
        // boot recovery drops, and one after it a chunk that the machine it
        // was written on can tell is empty. A row alone would wait a day for
        // bytes that never were, since no other server can know that.
        self.media.begin(&storage_key).await?;
        let opened = self
            .chunks
            .open(&Chunk {
                storage_key: key,
                recording_id,
                camera_id: self.camera_id,
                started_at,
                ended_at: started_at,
                size_bytes: 0,
                state: ChunkState::Open,
                motion: false,
                tier: falcon_db::ChunkTier::Pending,
            })
            .await;
        if let Err(error) = opened {
            if let Err(e) = self.media.discard_spooled(&storage_key).await {
                warn!(key = %storage_key, error = %e,
                    "an empty spool entry is left until the next boot");
            }
            return Err(error.into());
        }
        debug!(key = %storage_key, "chunk opened");
        Ok(OpenChunk {
            key: storage_key,
            _claim: claim,
            recording_id,
            started_at,
            media: Duration::ZERO,
            ended_at: started_at,
            motion: false,
        })
    }

    async fn seal_locked(&self, open: &mut Option<OpenChunk>) -> Result<bool, RecordError> {
        let Some(chunk) = open.take() else {
            return Ok(false);
        };
        let started = std::time::Instant::now();
        // On failure the chunk stays open in the database and in the spool,
        // and dropping it here releases its claim: the runtime sweep retries
        // the seal ([`crate::retry_unowned_chunks`]).
        let size = seal_indexed(
            &self.media,
            self.chunks.as_ref(),
            &chunk.key,
            self.camera_id,
        )
        .await?;
        self.chunks
            .seal(chunk.key.as_str(), chunk.ended_at, size, chunk.motion)
            .await?;
        histogram!("falcon_recorder_chunk_seal_seconds").record(started.elapsed().as_secs_f64());
        counter!("falcon_recorder_chunks_sealed_total",
            "camera" => self.camera_id.to_string())
        .increment(1);
        debug!(key = %chunk.key, size, media_secs = chunk.media.as_secs_f64(), "chunk sealed");
        Ok(true)
    }
}

impl std::fmt::Debug for ChunkWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkWriter")
            .field("camera_id", &self.camera_id)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}
