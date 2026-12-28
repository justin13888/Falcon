//! Chunks: the stored objects fragments are appended into (migration 0010,
//! adr/0036). A chunk's fragments are its `segments` rows, which this
//! table's delete cascades to.

mod delete;
mod footage;
mod rows;
mod store;

use async_trait::async_trait;
use falcon_core::{CameraId, ReplicaId};
use jiff::Timestamp;

use crate::error::DbError;
use crate::pool::Pool;
use crate::types::{Chunk, ChunkTier, DeletionReason, FootageDeletion, Recording, Segment};

/// One camera's sealed footage of one tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierUsage {
    pub camera_id: CameraId,
    pub tier: ChunkTier,
    pub bytes: u64,
    /// The part of `bytes` in chunks that ended in the asked window.
    pub window_bytes: u64,
    /// The part of `bytes` in chunks a retention hold pins (adr/0066).
    pub held_bytes: u64,
    /// When the oldest of these chunks no hold pins ended; `None` when all
    /// are held. A held chunk outlives what retention deletes around it, so
    /// its age says nothing about the rest.
    pub oldest_unheld_at: Option<Timestamp>,
}

/// What one camera wrote over a stretch of time: its sealed chunks that
/// ended in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraWrites {
    pub camera_id: CameraId,
    pub chunks: u64,
    pub bytes: u64,
    /// When the first of them starts and the last ends.
    pub started_at: Timestamp,
    pub ended_at: Timestamp,
}

/// Whose open chunk it is, to the replica that asked (adr/0075).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkWriter {
    /// Its own. A process alone on its database owns every open chunk.
    Own,
    /// Another replica's, which is running and may be appending to it.
    Running,
    /// Of a replica that is gone, or of nobody known. Its bytes are in that
    /// replica's spool, which may still come back.
    Gone,
}

/// A chunk still open, and whose it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenChunk {
    pub chunk: Chunk,
    pub writer: ChunkWriter,
}

/// A chunk with its recording and its fragments, in byte order: every row
/// playing it takes.
#[derive(Debug, Clone, PartialEq)]
pub struct ChunkFootage {
    pub recording: Recording,
    pub chunk: Chunk,
    pub segments: Vec<Segment>,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ChunkRepo: Send + Sync + 'static {
    /// Record a chunk the recorder is about to append to. Its spool entry
    /// exists by then and is still empty, so a crash leaves neither a row
    /// whose writer's machine has nothing for it, nor spooled bytes no row
    /// names (adr/0091).
    async fn open(&self, chunk: &Chunk) -> Result<(), DbError>;
    /// Mark an uploaded chunk sealed, with its end, size, and whether the
    /// motion gate saw motion in it (adr/0066).
    async fn seal(
        &self,
        key: &str,
        ended_at: Timestamp,
        size_bytes: u64,
        motion: bool,
    ) -> Result<(), DbError>;
    async fn get(&self, key: &str) -> Result<Option<Chunk>, DbError>;
    /// The chunk with its recording and its fragments: what the index it
    /// is stored with says (adr/0087).
    async fn footage(&self, key: &str) -> Result<Option<ChunkFootage>, DbError>;
    /// Take in a stored chunk this database lacks, or has as still open,
    /// with its fragments and, where that is missing too, its recording
    /// (adr/0087). Returns `false`, changing nothing, when it is already
    /// sealed. A camera this database lacks is `NotFound("camera")`, and a
    /// fragment in another's place `Conflict`; both change nothing.
    async fn restore(&self, footage: &ChunkFootage) -> Result<bool, DbError>;
    /// Chunks still open, oldest first: ones being written, and ones a crash
    /// left behind.
    async fn list_open(&self, limit: u32) -> Result<Vec<OpenChunk>, DbError>;
    /// Whether an active retention hold pins the chunk (adr/0066): asked
    /// just before each deletion, since the feeds below were read earlier.
    async fn is_held(&self, key: &str) -> Result<bool, DbError>;
    /// Every camera's sealed chunks in the order a full store gives them up:
    /// every non-event chunk oldest end first, then the event chunks oldest
    /// end first. A chunk awaiting its tier is not an event yet; one a
    /// retention hold pins is never a candidate (adr/0066).
    async fn list_eviction_candidates(&self, limit: u32) -> Result<Vec<Chunk>, DbError>;
    /// The bytes of every camera's sealed chunks: the footage the store
    /// holds.
    async fn sealed_bytes(&self) -> Result<u64, DbError>;
    /// The part of [`Self::sealed_bytes`] a retention hold pins (adr/0066),
    /// which eviction cannot reclaim.
    async fn held_bytes(&self) -> Result<u64, DbError>;
    /// What each camera wrote in `(after, until]`, by chunk end. A camera
    /// that sealed nothing in it is absent.
    async fn writes_between(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<CameraWrites>, DbError>;
    /// One camera's sealed chunks of `tier` that ended before
    /// `ended_before`, oldest end first: retention's feed for tiering
    /// (`Pending`) and for each tier's expiry (adr/0066). A chunk a
    /// retention hold pins is left out of an expiry feed, but tiered like
    /// any other, so it counts towards the quota (adr/0066).
    async fn list_sealed_in_tier(
        &self,
        camera_id: CameraId,
        tier: ChunkTier,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<Chunk>, DbError>;
    /// Record what retention keeps a chunk as. 0 rows → `NotFound`.
    async fn set_tier(&self, key: &str, tier: ChunkTier) -> Result<(), DbError>;
    /// Mark as having motion the camera's sealed chunks still awaiting
    /// their tier that end after `after`: motion analysis reported late
    /// (adr/0066). Returns how many it marked.
    async fn mark_motion_after(
        &self,
        camera_id: CameraId,
        after: Timestamp,
    ) -> Result<u64, DbError>;
    /// Whether any of the camera's sealed chunks with motion overlaps
    /// `[from, to]`: the motion-mode pre- and post-roll check.
    async fn motion_between(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<bool, DbError>;
    /// The bytes of the camera's tiered chunks: what its quota counts. A
    /// sealed chunk still awaiting its tier is not counted (adr/0066).
    async fn tiered_bytes(&self, camera_id: CameraId) -> Result<u64, DbError>;
    /// Every camera's sealed bytes by tier, how many of them ended in
    /// `(after, until]` and how many are held, and its oldest unheld: what
    /// storage forecasts are made from (adr/0067, adr/0066).
    /// Reads every chunk row.
    async fn usage_by_tier(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<TierUsage>, DbError>;
    /// The camera's tiered chunks in quota-eviction order: every non-event
    /// chunk oldest end first, then the event chunks oldest end first. A
    /// chunk awaiting its tier, or pinned by a retention hold, is never a
    /// candidate (adr/0066).
    async fn list_quota_candidates(
        &self,
        camera_id: CameraId,
        limit: u32,
    ) -> Result<Vec<Chunk>, DbError>;
    /// Delete a chunk and, by cascade, its fragment rows, with the activity
    /// rows its camera has no other footage from (adr/0070). `reason` is
    /// kept, with what it was of (adr/0095); `None` is for a chunk that had
    /// nothing in it.
    async fn delete(&self, key: &str, reason: Option<DeletionReason>) -> Result<(), DbError>;
    /// What was deleted of the camera's footage from between `from` and
    /// `to`, by hour of footage, oldest first.
    async fn deletions(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FootageDeletion>, DbError>;
}

#[derive(Debug, Clone)]
pub struct SqlxChunkRepo {
    pool: Pool,
    writer: Option<ReplicaId>,
}

impl SqlxChunkRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool, writer: None }
    }

    /// Sign the chunks opened from here on as `writer`'s, and tell them from
    /// other replicas'. `None` is a process alone on its database.
    #[must_use]
    pub fn with_writer(self, writer: Option<ReplicaId>) -> Self {
        Self { writer, ..self }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
