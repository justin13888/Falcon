//! Chunks: the stored objects fragments are appended into (migration 0010,
//! adr/0008). A chunk's fragments are its `segments` rows, which this
//! table's delete cascades to.

use async_trait::async_trait;
use falcon_core::{ActivityBucketRow, CameraId, RecordingId, ReplicaId};
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use super::activity::{DELETE_RUN_SQL, FOOTAGE_SQL, Footage, runs};
use super::camera_lease::on_clock;
use super::hold::held_chunk;
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Chunk, ChunkState, ChunkTier};

/// One camera's sealed footage of one tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierUsage {
    pub camera_id: CameraId,
    pub tier: ChunkTier,
    pub bytes: u64,
    /// The part of `bytes` in chunks that ended in the asked window.
    pub window_bytes: u64,
    /// The part of `bytes` in chunks a retention hold pins (adr/0064).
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

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ChunkRepo: Send + Sync + 'static {
    /// Record a chunk the recorder is about to append to. Its row exists
    /// before its spool entry, so a crash never leaves spooled bytes no row
    /// names that recovery cannot attribute.
    async fn open(&self, chunk: &Chunk) -> Result<(), DbError>;
    /// Mark an uploaded chunk sealed, with its end, size, and whether the
    /// motion gate saw motion in it (adr/0044).
    async fn seal(
        &self,
        key: &str,
        ended_at: Timestamp,
        size_bytes: u64,
        motion: bool,
    ) -> Result<(), DbError>;
    async fn get(&self, key: &str) -> Result<Option<Chunk>, DbError>;
    /// Chunks still open, oldest first: ones being written, and ones a crash
    /// left behind.
    async fn list_open(&self, limit: u32) -> Result<Vec<OpenChunk>, DbError>;
    /// Whether an active retention hold pins the chunk (adr/0064): asked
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
    /// The part of [`Self::sealed_bytes`] a retention hold pins (adr/0064),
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
    /// (`Pending`) and for each tier's expiry (adr/0044). A chunk a
    /// retention hold pins is left out of an expiry feed, but tiered like
    /// any other, so it counts towards the quota (adr/0064).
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
    /// (adr/0053). Returns how many it marked.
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
    /// sealed chunk still awaiting its tier is not counted (adr/0044).
    async fn tiered_bytes(&self, camera_id: CameraId) -> Result<u64, DbError>;
    /// Every camera's sealed bytes by tier, how many of them ended in
    /// `(after, until]` and how many are held, and its oldest unheld: what
    /// storage forecasts are made from (adr/0060, adr/0064).
    /// Reads every chunk row.
    async fn usage_by_tier(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<TierUsage>, DbError>;
    /// The camera's tiered chunks in quota-eviction order: every non-event
    /// chunk oldest end first, then the event chunks oldest end first. A
    /// chunk awaiting its tier, or pinned by a retention hold, is never a
    /// candidate (adr/0044, adr/0064).
    async fn list_quota_candidates(
        &self,
        camera_id: CameraId,
        limit: u32,
    ) -> Result<Vec<Chunk>, DbError>;
    /// Delete a chunk and, by cascade, its fragment rows, with the activity
    /// rows its camera has no other footage from (adr/0070).
    async fn delete(&self, key: &str) -> Result<(), DbError>;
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

/// Every `chunks` column, in the order `open` binds them; a macro so queries
/// stay `&'static str` (`concat!`).
macro_rules! columns {
    () => {
        "storage_key, recording_id, camera_id, started_at, ended_at, size_bytes, state, motion, tier"
    };
}

#[async_trait]
impl ChunkRepo for SqlxChunkRepo {
    #[instrument(skip(self), fields(key = %chunk.storage_key))]
    async fn open(&self, chunk: &Chunk) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "INSERT INTO chunks (",
            columns!(),
            ", writer) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"
        ))
        .bind(&chunk.storage_key)
        .bind(chunk.recording_id.to_string())
        .bind(chunk.camera_id.to_string())
        .bind(SqlTimestamp(chunk.started_at))
        .bind(SqlTimestamp(chunk.ended_at))
        .bind(i64::try_from(chunk.size_bytes).unwrap_or(i64::MAX))
        .bind(chunk.state.as_str())
        .bind(chunk.motion)
        .bind(chunk.tier.as_str())
        .bind(self.writer.map(|id| id.to_string()))
        .execute(p)
        .await
        .map_err(|e| DbError::from_sqlx("chunk", chunk.storage_key.clone(), e))?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self), fields(key))]
    async fn seal(
        &self,
        key: &str,
        ended_at: Timestamp,
        size_bytes: u64,
        motion: bool,
    ) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE chunks SET state = 'sealed', ended_at = $1, size_bytes = $2, motion = $3 \
             WHERE storage_key = $4",
        )
        .bind(SqlTimestamp(ended_at))
        .bind(i64::try_from(size_bytes).unwrap_or(i64::MAX))
        .bind(motion)
        .bind(key)
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "chunk",
                id: key.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(key))]
    async fn get(&self, key: &str) -> Result<Option<Chunk>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM chunks WHERE storage_key = $1"
        ))
        .bind(key)
        .fetch_optional(p)
        .await?
        .as_ref()
        .map(row_to_chunk)
        .transpose())
    }

    #[instrument(skip(self), fields(limit))]
    async fn list_open(&self, limit: u32) -> Result<Vec<OpenChunk>, DbError> {
        let me = self.writer.map(|id| id.to_string());
        on_clock!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            ", writer, EXISTS (SELECT 1 FROM replicas r \
                WHERE r.id = chunks.writer AND r.expires_at > ",
            now!(),
            ") AS running FROM chunks WHERE state = 'open' \
             ORDER BY started_at ASC LIMIT $1"
        ))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(|row| {
            let writer: Option<String> = row.column("writer")?;
            let writer = if me.is_none() || writer == me {
                ChunkWriter::Own
            } else if row.column("running")? {
                ChunkWriter::Running
            } else {
                ChunkWriter::Gone
            };
            Ok(OpenChunk {
                chunk: row_to_chunk(row)?,
                writer,
            })
        })
        .collect())
    }

    #[instrument(skip(self), fields(key))]
    async fn is_held(&self, key: &str) -> Result<bool, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT storage_key FROM chunks WHERE storage_key = $1 AND ",
            held_chunk!("$2")
        ))
        .bind(key)
        .bind(SqlTimestamp(Timestamp::now()))
        .fetch_optional(p)
        .await?
        .is_some()))
    }

    #[instrument(skip(self), fields(limit))]
    async fn list_eviction_candidates(&self, limit: u32) -> Result<Vec<Chunk>, DbError> {
        // The order's expression is idx_chunks_eviction's (migration 0023).
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM chunks WHERE state = 'sealed' AND NOT ",
            held_chunk!("$1"),
            " ORDER BY CASE WHEN tier = 'event' THEN 1 ELSE 0 END ASC, ended_at ASC LIMIT $2"
        ))
        .bind(SqlTimestamp(Timestamp::now()))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_chunk)
        .collect())
    }

    #[instrument(skip(self))]
    async fn sealed_bytes(&self) -> Result<u64, DbError> {
        let total: Option<i64> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT CAST(SUM(size_bytes) AS BIGINT) FROM chunks WHERE state = 'sealed'"
        )
        .fetch_one(p)
        .await?);
        Ok(total.map_or(0, |t| u64::try_from(t).unwrap_or(0)))
    }

    #[instrument(skip(self))]
    async fn held_bytes(&self) -> Result<u64, DbError> {
        // Asked chunk by chunk, so only of the cameras with a hold.
        let total: Option<i64> = on_pool!(self.pool, |p| sqlx::query_scalar(concat!(
            "SELECT CAST(SUM(size_bytes) AS BIGINT) FROM chunks WHERE state = 'sealed' \
             AND camera_id IN (SELECT camera_id FROM retention_holds) AND ",
            held_chunk!("$1")
        ))
        .bind(SqlTimestamp(Timestamp::now()))
        .fetch_one(p)
        .await?);
        Ok(total.map_or(0, |t| u64::try_from(t).unwrap_or(0)))
    }

    #[instrument(skip(self))]
    async fn writes_between(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<CameraWrites>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT camera_id, COUNT(*) AS chunks, CAST(SUM(size_bytes) AS BIGINT) AS bytes, \
             MIN(started_at) AS started_at, MAX(ended_at) AS ended_at \
             FROM chunks WHERE state = 'sealed' AND ended_at > $1 AND ended_at <= $2 \
             GROUP BY camera_id"
        )
        .bind(SqlTimestamp(after))
        .bind(SqlTimestamp(until))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_writes)
        .collect())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, tier = tier.as_str(), limit))]
    async fn list_sealed_in_tier(
        &self,
        camera_id: CameraId,
        tier: ChunkTier,
        ended_before: Timestamp,
        limit: u32,
    ) -> Result<Vec<Chunk>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM chunks \
             WHERE camera_id = $1 AND state = 'sealed' AND tier = $2 AND ended_at < $3 \
             AND (tier = 'pending' OR NOT ",
            held_chunk!("$4"),
            ") ORDER BY ended_at ASC LIMIT $5"
        ))
        .bind(camera_id.to_string())
        .bind(tier.as_str())
        .bind(SqlTimestamp(ended_before))
        .bind(SqlTimestamp(Timestamp::now()))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_chunk)
        .collect())
    }

    #[instrument(skip(self), fields(key, tier = tier.as_str()))]
    async fn set_tier(&self, key: &str, tier: ChunkTier) -> Result<(), DbError> {
        let affected = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE chunks SET tier = $1 WHERE storage_key = $2"
        )
        .bind(tier.as_str())
        .bind(key)
        .execute(p)
        .await?
        .rows_affected());
        if affected == 0 {
            return Err(DbError::NotFound {
                entity: "chunk",
                id: key.to_string(),
            });
        }
        Ok(())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn mark_motion_after(
        &self,
        camera_id: CameraId,
        after: Timestamp,
    ) -> Result<u64, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query(
            "UPDATE chunks SET motion = $1 \
             WHERE camera_id = $2 AND state = 'sealed' AND tier = 'pending' \
             AND ended_at > $3 AND motion = $4"
        )
        .bind(true)
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(after))
        .bind(false)
        .execute(p)
        .await?
        .rows_affected()))
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn motion_between(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
    ) -> Result<bool, DbError> {
        let found = on_pool!(self.pool, |p| sqlx::query(
            "SELECT storage_key FROM chunks \
             WHERE camera_id = $1 AND state = 'sealed' AND motion = $2 \
             AND started_at <= $3 AND ended_at >= $4 LIMIT 1"
        )
        .bind(camera_id.to_string())
        .bind(true)
        .bind(SqlTimestamp(to))
        .bind(SqlTimestamp(from))
        .fetch_optional(p)
        .await?
        .is_some());
        Ok(found)
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn tiered_bytes(&self, camera_id: CameraId) -> Result<u64, DbError> {
        let total: Option<i64> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT CAST(SUM(size_bytes) AS BIGINT) FROM chunks \
             WHERE camera_id = $1 AND state = 'sealed' AND tier <> 'pending'"
        )
        .bind(camera_id.to_string())
        .fetch_one(p)
        .await?);
        Ok(total.map_or(0, |t| u64::try_from(t).unwrap_or(0)))
    }

    #[instrument(skip(self))]
    async fn usage_by_tier(
        &self,
        after: Timestamp,
        until: Timestamp,
    ) -> Result<Vec<TierUsage>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT camera_id, tier, CAST(SUM(size_bytes) AS BIGINT) AS bytes, \
             CAST(SUM(CASE WHEN ended_at > $1 AND ended_at <= $2 THEN size_bytes ELSE 0 END) \
             AS BIGINT) AS window_bytes, \
             CAST(SUM(CASE WHEN held THEN size_bytes ELSE 0 END) AS BIGINT) AS held_bytes, \
             MIN(CASE WHEN held THEN NULL ELSE ended_at END) AS oldest_unheld_at \
             FROM (SELECT camera_id, tier, size_bytes, ended_at, ",
            held_chunk!("$3"),
            " AS held FROM chunks WHERE state = 'sealed') AS c GROUP BY camera_id, tier"
        ))
        .bind(SqlTimestamp(after))
        .bind(SqlTimestamp(until))
        .bind(SqlTimestamp(Timestamp::now()))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_usage)
        .collect())
    }

    #[instrument(skip(self), fields(camera_id = %camera_id, limit))]
    async fn list_quota_candidates(
        &self,
        camera_id: CameraId,
        limit: u32,
    ) -> Result<Vec<Chunk>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(concat!(
            "SELECT ",
            columns!(),
            " FROM chunks WHERE camera_id = $1 AND state = 'sealed' AND tier <> 'pending' \
             AND NOT ",
            held_chunk!("$2"),
            " ORDER BY CASE WHEN tier = 'event' THEN 1 ELSE 0 END ASC, ended_at ASC LIMIT $3"
        ))
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(Timestamp::now()))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_chunk)
        .collect())
    }

    #[instrument(skip(self), fields(key))]
    async fn delete(&self, key: &str) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            let gone = sqlx::query(
                "DELETE FROM chunks WHERE storage_key = $1 RETURNING camera_id, started_at, ended_at",
            )
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(gone) = gone {
                let camera: String = gone.column("camera_id")?;
                let first = ActivityBucketRow::index(gone.column::<SqlTimestamp>("started_at")?.0);
                let last = ActivityBucketRow::index(gone.column::<SqlTimestamp>("ended_at")?.0);
                let left = Footage::from_rows(
                    &sqlx::query(FOOTAGE_SQL)
                        .bind(&camera)
                        .bind(SqlTimestamp(ActivityBucketRow::start(first)))
                        .bind(SqlTimestamp(ActivityBucketRow::start(last + 1)))
                        .fetch_all(&mut *tx)
                        .await?,
                )?;
                let buckets: Vec<i64> = sqlx::query_scalar(
                    "SELECT bucket FROM activity_buckets
                     WHERE camera_id = $1 AND bucket BETWEEN $2 AND $3 ORDER BY bucket",
                )
                .bind(&camera)
                .bind(first)
                .bind(last)
                .fetch_all(&mut *tx)
                .await?;
                // An open chunk may yet seal short of these, so the sweep must
                // judge them again.
                let waiting = buckets.iter().copied().filter(|b| left.only_open(*b));
                for (from, to) in runs(waiting) {
                    sqlx::query(
                        "UPDATE activity_buckets SET has_footage = FALSE
                         WHERE camera_id = $1 AND bucket BETWEEN $2 AND $3",
                    )
                    .bind(&camera)
                    .bind(from)
                    .bind(to)
                    .execute(&mut *tx)
                    .await?;
                }
                for (from, to) in runs(buckets.into_iter().filter(|b| !left.any(*b))) {
                    sqlx::query(DELETE_RUN_SQL)
                        .bind(&camera)
                        .bind(from)
                        .bind(to)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            tx.commit().await?;
        });
        Ok(())
    }
}

fn parse_uuid(row: &impl DbRow, column: &str) -> Result<Uuid, DbError> {
    let text: String = row.column(column)?;
    Uuid::parse_str(&text).map_err(|e| DbError::InvalidRow {
        entity: "chunk",
        source: format!("invalid chunk.{column} {text:?}: {e}").into(),
    })
}

fn parse_tier(row: &impl DbRow) -> Result<ChunkTier, DbError> {
    let tier: String = row.column("tier")?;
    ChunkTier::parse(&tier).ok_or_else(|| DbError::InvalidRow {
        entity: "chunk",
        source: format!("invalid chunk.tier {tier:?}").into(),
    })
}

fn row_to_usage(row: &impl DbRow) -> Result<TierUsage, DbError> {
    let bytes = |column| -> Result<u64, DbError> {
        let value: i64 = row.column(column)?;
        Ok(u64::try_from(value).unwrap_or(0))
    };
    Ok(TierUsage {
        camera_id: CameraId::from_uuid(parse_uuid(row, "camera_id")?),
        tier: parse_tier(row)?,
        bytes: bytes("bytes")?,
        window_bytes: bytes("window_bytes")?,
        held_bytes: bytes("held_bytes")?,
        oldest_unheld_at: row
            .column::<Option<SqlTimestamp>>("oldest_unheld_at")?
            .map(|t| t.0),
    })
}

fn row_to_writes(row: &impl DbRow) -> Result<CameraWrites, DbError> {
    let count = |column| -> Result<u64, DbError> {
        let value: i64 = row.column(column)?;
        Ok(u64::try_from(value).unwrap_or(0))
    };
    Ok(CameraWrites {
        camera_id: CameraId::from_uuid(parse_uuid(row, "camera_id")?),
        chunks: count("chunks")?,
        bytes: count("bytes")?,
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<SqlTimestamp>("ended_at")?.0,
    })
}

fn row_to_chunk(row: &impl DbRow) -> Result<Chunk, DbError> {
    let state: String = row.column("state")?;
    let size_bytes: i64 = row.column("size_bytes")?;
    Ok(Chunk {
        storage_key: row.column("storage_key")?,
        recording_id: RecordingId::from_uuid(parse_uuid(row, "recording_id")?),
        camera_id: CameraId::from_uuid(parse_uuid(row, "camera_id")?),
        started_at: row.column::<SqlTimestamp>("started_at")?.0,
        ended_at: row.column::<SqlTimestamp>("ended_at")?.0,
        size_bytes: u64::try_from(size_bytes).unwrap_or(0),
        state: ChunkState::parse(&state).ok_or_else(|| DbError::InvalidRow {
            entity: "chunk",
            source: format!("invalid chunk.state {state:?}").into(),
        })?,
        motion: row.column("motion")?,
        tier: parse_tier(row)?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::repositories::hold::{Hold, HoldRepo, SqlxHoldRepo};
    use crate::repositories::recording::{RecordingRepo, SqlxRecordingRepo};
    use crate::repositories::review::{ReviewRepo, SqlxReviewRepo};
    use crate::repositories::segment::{SegmentRepo, SqlxSegmentRepo};
    use crate::testing::contract_tests;
    use crate::types::{Camera, Segment};
    use falcon_core::{
        CameraState, ClipRange, ExportId, HoldId, ReviewItemId, ReviewItemRow, ReviewSeverity,
        SegmentId,
    };

    contract_tests!(
        open_seal_get_round_trip,
        expiry_and_eviction_feeds_take_sealed_chunks_by_end,
        tiers_partition_the_expiry_feed,
        motion_between_sees_only_sealed_chunks_with_motion,
        late_motion_marks_only_pending_sealed_chunks_ending_after_it,
        quota_counts_tiered_bytes_and_evicts_events_last,
        eviction_lists_every_cameras_events_last,
        writes_are_summed_by_camera_over_chunk_ends,
        usage_is_split_by_camera_and_tier_and_windowed_by_end,
        held_chunks_leave_every_deletion_feed,
        delete_cascades_to_the_fragment_index,
    );

    async fn setup(pool: Pool) -> (Pool, CameraId, RecordingId) {
        let cam = Camera {
            id: CameraId::new(),
            name: "c".into(),
            url: "rtsp://".into(),
            transport: "tcp".into(),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: Timestamp::now(),
            updated_at: Timestamp::now(),
        };
        SqlxCameraRepo::new(pool.clone())
            .create(&cam)
            .await
            .unwrap();
        let rec = SqlxRecordingRepo::new(pool.clone())
            .start(cam.id, Timestamp::now())
            .await
            .unwrap();
        (pool, cam.id, rec.id)
    }

    fn chunk(cam: CameraId, rec: RecordingId, n: u32, started_at: Timestamp) -> Chunk {
        Chunk {
            storage_key: format!("cameras/{cam}/chunk-{n:08}.chunk"),
            recording_id: rec,
            camera_id: cam,
            started_at,
            ended_at: started_at,
            size_bytes: 0,
            state: ChunkState::Open,
            motion: false,
            tier: ChunkTier::Pending,
        }
    }

    async fn open_seal_get_round_trip(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool);
        let started = Timestamp::now();
        let c = chunk(cam, rec, 0, started);
        repo.open(&c).await.unwrap();
        assert_eq!(repo.get(&c.storage_key).await.unwrap().unwrap(), c);
        assert_eq!(
            repo.list_open(10).await.unwrap(),
            vec![OpenChunk {
                chunk: c.clone(),
                writer: ChunkWriter::Own
            }]
        );

        let ended = started + SignedDuration::from_secs(60);
        repo.seal(&c.storage_key, ended, 4096, true).await.unwrap();
        let sealed = repo.get(&c.storage_key).await.unwrap().unwrap();
        assert_eq!(sealed.state, ChunkState::Sealed);
        assert_eq!(sealed.ended_at, ended);
        assert_eq!(sealed.size_bytes, 4096);
        assert!(sealed.motion, "the seal records the motion mark");
        assert_eq!(sealed.tier, ChunkTier::Pending, "sealing decides no tier");
        assert!(repo.list_open(10).await.unwrap().is_empty());

        let missing = repo.seal("nope", ended, 1, false).await.unwrap_err();
        assert!(matches!(missing, DbError::NotFound { .. }));
        let dup = repo.open(&c).await.unwrap_err();
        assert!(matches!(dup, DbError::Conflict { .. }));
    }

    /// Retention sees only sealed chunks that ended before the cutoff, of
    /// its own camera, oldest end first; eviction sees every camera's.
    async fn expiry_and_eviction_feeds_take_sealed_chunks_by_end(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool);
        let base = Timestamp::now() - SignedDuration::from_hours(48);
        for n in [2u32, 0, 1] {
            let start = base + SignedDuration::from_mins(i64::from(n));
            let c = chunk(cam, rec, n, start);
            repo.open(&c).await.unwrap();
            repo.seal(
                &c.storage_key,
                start + SignedDuration::from_secs(60),
                1,
                false,
            )
            .await
            .unwrap();
        }
        // Open, and older than every cutoff: never retention's to take.
        repo.open(&chunk(cam, rec, 9, base - SignedDuration::from_hours(1)))
            .await
            .unwrap();

        let cutoff = base + SignedDuration::from_secs(150);
        let expired = repo
            .list_sealed_in_tier(cam, ChunkTier::Pending, cutoff, 10)
            .await
            .unwrap();
        let names: Vec<_> = expired.iter().map(|c| c.storage_key.as_str()).collect();
        assert_eq!(
            names,
            [
                format!("cameras/{cam}/chunk-00000000.chunk"),
                format!("cameras/{cam}/chunk-00000001.chunk"),
            ]
        );
        assert!(
            repo.list_sealed_in_tier(CameraId::new(), ChunkTier::Pending, cutoff, 10)
                .await
                .unwrap()
                .is_empty()
        );
        let oldest = repo.list_eviction_candidates(2).await.unwrap();
        assert_eq!(oldest, expired);
    }

    /// Migration 0010 turns every pre-chunk segment, which was its own
    /// object, into a sealed one-fragment chunk at offset 0, so it stays
    /// readable and retention can delete it. SQLite only: a PostgreSQL
    /// database is new with this backend, so none holds pre-chunk rows.
    #[tokio::test]
    async fn migration_0010_turns_each_legacy_segment_into_a_chunk() {
        let pool = Pool::connect(&falcon_core::DatabaseConfig {
            url: "sqlite::memory:".into(),
            max_connections: 1,
            ..falcon_core::DatabaseConfig::default()
        })
        .await
        .unwrap();
        for sql in [
            include_str!("../../migrations/sqlite/0001_init.sql"),
            include_str!("../../migrations/sqlite/0002_face_recognition.sql"),
            include_str!("../../migrations/sqlite/0003_audit.sql"),
            include_str!("../../migrations/sqlite/0004_recording_init_key.sql"),
            include_str!("../../migrations/sqlite/0005_audio_events.sql"),
            include_str!("../../migrations/sqlite/0006_camera_zones.sql"),
            include_str!("../../migrations/sqlite/0007_event_footage_linkage.sql"),
            include_str!("../../migrations/sqlite/0008_face_match_enrollment_is_a_hint.sql"),
            include_str!("../../migrations/sqlite/0009_event_journal.sql"),
        ] {
            sqlx::raw_sql(sql).execute(pool.sqlite()).await.unwrap();
        }
        let cam = CameraId::new();
        let rec = RecordingId::new();
        let now = SqlTimestamp(Timestamp::now());
        sqlx::query(
            "INSERT INTO cameras (id, name, url, created_at, updated_at) VALUES (?, 'c', 'rtsp://', ?, ?)",
        )
        .bind(cam.to_string())
        .bind(now)
        .bind(now)
        .execute(pool.sqlite())
        .await
        .unwrap();
        sqlx::query("INSERT INTO recordings (id, camera_id, started_at) VALUES (?, ?, ?)")
            .bind(rec.to_string())
            .bind(cam.to_string())
            .bind(now)
            .execute(pool.sqlite())
            .await
            .unwrap();
        for (sequence, size, key) in [(0i64, 100i64, "k/seg-0.m4s"), (1, 200, "k/seg-1.m4s")] {
            sqlx::query(
                "INSERT INTO segments (id, recording_id, camera_id, sequence, started_at, \
                 duration_seconds, size_bytes, storage_key, content_type) \
                 VALUES (?, ?, ?, ?, ?, 2.0, ?, ?, 'video/iso.segment')",
            )
            .bind(SegmentId::new().to_string())
            .bind(rec.to_string())
            .bind(cam.to_string())
            .bind(sequence)
            .bind(now)
            .bind(size)
            .bind(key)
            .execute(pool.sqlite())
            .await
            .unwrap();
        }

        for sql in [
            include_str!("../../migrations/sqlite/0010_chunked_storage.sql"),
            include_str!("../../migrations/sqlite/0011_camera_masks.sql"),
            include_str!("../../migrations/sqlite/0012_review_items.sql"),
            include_str!("../../migrations/sqlite/0013_identity.sql"),
            include_str!("../../migrations/sqlite/0015_recording_tiers.sql"),
        ] {
            sqlx::raw_sql(sql).execute(pool.sqlite()).await.unwrap();
        }

        let chunks = SqlxChunkRepo::new(pool.clone());
        let segments = SqlxSegmentRepo::new(pool);
        for (key, size) in [("k/seg-0.m4s", 100u64), ("k/seg-1.m4s", 200)] {
            let chunk = chunks.get(key).await.unwrap().unwrap();
            assert_eq!(chunk.state, ChunkState::Sealed);
            assert_eq!(chunk.size_bytes, size);
            // Migration 0015: footage from before tiers stays continuous.
            assert_eq!(chunk.tier, ChunkTier::Continuous);
            assert!(chunk.motion);
            assert_eq!(chunk.recording_id, rec);
            let fragments = segments.list_for_chunk(key).await.unwrap();
            assert_eq!(fragments.len(), 1);
            assert_eq!(fragments[0].byte_offset, 0);
            assert_eq!(fragments[0].size_bytes, size);
        }
    }

    /// Open, then seal, chunk `n` of `minutes` length starting `start`.
    async fn sealed(
        repo: &SqlxChunkRepo,
        (cam, rec): (CameraId, RecordingId),
        n: u32,
        start: Timestamp,
        size: u64,
        motion: bool,
    ) -> Chunk {
        let c = chunk(cam, rec, n, start);
        repo.open(&c).await.unwrap();
        repo.seal(
            &c.storage_key,
            start + SignedDuration::from_secs(60),
            size,
            motion,
        )
        .await
        .unwrap();
        repo.get(&c.storage_key).await.unwrap().unwrap()
    }

    /// A chunk leaves the pending feed once tiered and appears in its
    /// tier's feed only; an unknown key is `NotFound`.
    async fn tiers_partition_the_expiry_feed(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool);
        let base = Timestamp::now() - SignedDuration::from_hours(1);
        let a = sealed(&repo, (cam, rec), 0, base, 1, false).await;
        let b = sealed(
            &repo,
            (cam, rec),
            1,
            base + SignedDuration::from_mins(1),
            1,
            false,
        )
        .await;
        let now = Timestamp::now();
        let keys = |chunks: Vec<Chunk>| -> Vec<String> {
            chunks.into_iter().map(|c| c.storage_key).collect()
        };

        repo.set_tier(&a.storage_key, ChunkTier::Event)
            .await
            .unwrap();
        assert_eq!(
            keys(
                repo.list_sealed_in_tier(cam, ChunkTier::Pending, now, 10)
                    .await
                    .unwrap()
            ),
            [b.storage_key.clone()]
        );
        assert_eq!(
            keys(
                repo.list_sealed_in_tier(cam, ChunkTier::Event, now, 10)
                    .await
                    .unwrap()
            ),
            [a.storage_key.clone()]
        );
        assert!(
            repo.list_sealed_in_tier(cam, ChunkTier::Event, base, 10)
                .await
                .unwrap()
                .is_empty(),
            "only chunks that ended before the bound"
        );
        assert_eq!(
            repo.get(&a.storage_key).await.unwrap().unwrap().tier,
            ChunkTier::Event
        );
        assert!(matches!(
            repo.set_tier("nope", ChunkTier::Discard).await.unwrap_err(),
            DbError::NotFound { .. }
        ));
    }

    /// The pre/post-roll check sees a sealed chunk with motion overlapping
    /// the range, inclusively, and nothing else.
    async fn motion_between_sees_only_sealed_chunks_with_motion(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool);
        let base = Timestamp::now() - SignedDuration::from_hours(1);
        let min = |m: i64| base + SignedDuration::from_mins(m);
        // [0, 1] still, [1, 2] motion, [5, 5] open (unsealed).
        sealed(&repo, (cam, rec), 0, min(0), 1, false).await;
        sealed(&repo, (cam, rec), 1, min(1), 1, true).await;
        repo.open(&chunk(cam, rec, 5, min(5))).await.unwrap();

        assert!(repo.motion_between(cam, min(2), min(3)).await.unwrap());
        assert!(
            repo.motion_between(cam, min(0), min(1)).await.unwrap(),
            "touching counts"
        );
        assert!(!repo.motion_between(cam, min(3), min(10)).await.unwrap());
        assert!(
            !repo
                .motion_between(CameraId::new(), min(0), min(3))
                .await
                .unwrap()
        );
    }

    /// Late motion (adr/0053) marks the camera's sealed chunks still
    /// awaiting their tier that end after it, and nothing else: not a chunk
    /// ending at it, not an open one (the recorder marks that in memory),
    /// not a tiered one, not another camera's.
    async fn late_motion_marks_only_pending_sealed_chunks_ending_after_it(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool.clone());
        let (other, other_rec) = {
            let (_, c, r) = setup(pool).await;
            (c, r)
        };
        let base = Timestamp::now() - SignedDuration::from_hours(1);
        let min = |m: i64| base + SignedDuration::from_mins(m);
        // Chunks span [m, m + 1] minutes.
        let before = sealed(&repo, (cam, rec), 0, min(0), 1, false).await;
        let onset = sealed(&repo, (cam, rec), 1, min(1), 1, false).await;
        let tiered = sealed(&repo, (cam, rec), 2, min(2), 1, false).await;
        repo.set_tier(&tiered.storage_key, ChunkTier::Continuous)
            .await
            .unwrap();
        let after = sealed(&repo, (cam, rec), 3, min(3), 1, false).await;
        let open = chunk(cam, rec, 4, min(4));
        repo.open(&open).await.unwrap();
        let elsewhere = sealed(&repo, (other, other_rec), 9, min(3), 1, false).await;

        // Motion from the end of chunk 0, inside chunk 1.
        assert_eq!(repo.mark_motion_after(cam, min(1)).await.unwrap(), 2);
        let motion = |c: &Chunk| {
            let repo = repo.clone();
            let key = c.storage_key.clone();
            async move { repo.get(&key).await.unwrap().unwrap().motion }
        };
        assert!(!motion(&before).await, "a chunk ending at the onset");
        assert!(motion(&onset).await);
        assert!(!motion(&tiered).await, "a chunk already tiered");
        assert!(motion(&after).await);
        assert!(!motion(&open).await, "an open chunk");
        assert!(!motion(&elsewhere).await, "another camera's chunk");
        assert_eq!(
            repo.mark_motion_after(cam, min(1)).await.unwrap(),
            0,
            "marking again changes nothing"
        );
    }

    /// The quota counts tiered sealed bytes only, never takes a chunk
    /// awaiting its tier, and evicts every non-event chunk before any event
    /// chunk, oldest first within each.
    async fn quota_counts_tiered_bytes_and_evicts_events_last(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool);
        assert_eq!(repo.tiered_bytes(cam).await.unwrap(), 0);
        let base = Timestamp::now() - SignedDuration::from_hours(1);
        let min = |m: i64| base + SignedDuration::from_mins(m);
        let old_event = sealed(&repo, (cam, rec), 0, min(0), 100, true).await;
        let continuous = sealed(&repo, (cam, rec), 1, min(1), 200, true).await;
        // Sealed but awaiting its tier: neither counted nor a candidate.
        let _pending = sealed(&repo, (cam, rec), 2, min(2), 300, true).await;
        repo.set_tier(&old_event.storage_key, ChunkTier::Event)
            .await
            .unwrap();
        repo.set_tier(&continuous.storage_key, ChunkTier::Continuous)
            .await
            .unwrap();
        repo.open(&chunk(cam, rec, 9, min(9))).await.unwrap();

        assert_eq!(repo.tiered_bytes(cam).await.unwrap(), 300);
        let order: Vec<_> = repo
            .list_quota_candidates(cam, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.storage_key)
            .collect();
        assert_eq!(order, [continuous.storage_key, old_event.storage_key]);
        assert_eq!(repo.tiered_bytes(CameraId::new()).await.unwrap(), 0);
    }

    /// Usage sums each camera's sealed chunks per tier, and its window takes
    /// a chunk by its end, exclusive of the start and inclusive of the end.
    /// Held bytes are counted once however many holds pin them, and the
    /// oldest is the oldest no hold pins.
    async fn usage_is_split_by_camera_and_tier_and_windowed_by_end(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let (_, other, other_rec) = setup(pool.clone()).await;
        let holds = SqlxHoldRepo::new(pool.clone());
        let repo = SqlxChunkRepo::new(pool);
        let base = Timestamp::now() - SignedDuration::from_hours(1);
        let min = |m: i64| base + SignedDuration::from_mins(m);
        assert!(repo.usage_by_tier(min(0), min(9)).await.unwrap().is_empty());
        // Chunk n ends at minute n + 1.
        for (n, size, tier) in [
            (0, 1, ChunkTier::Continuous),
            (1, 10, ChunkTier::Continuous),
            (2, 100, ChunkTier::Continuous),
            (3, 1_000, ChunkTier::Event),
        ] {
            let c = sealed(&repo, (cam, rec), n, min(i64::from(n)), size, false).await;
            repo.set_tier(&c.storage_key, tier).await.unwrap();
        }
        sealed(&repo, (other, other_rec), 0, min(1), 7, false).await;
        repo.open(&chunk(cam, rec, 9, min(9))).await.unwrap();

        let usage = || async {
            let mut usage = repo.usage_by_tier(min(1), min(3)).await.unwrap();
            usage.sort_by_key(|u| std::cmp::Reverse(u.bytes));
            usage
        };
        let row = |camera_id, tier, bytes, window_bytes, oldest| TierUsage {
            camera_id,
            tier,
            bytes,
            window_bytes,
            held_bytes: 0,
            oldest_unheld_at: Some(min(oldest)),
        };
        assert_eq!(
            usage().await,
            [
                row(cam, ChunkTier::Event, 1_000, 0, 4),
                row(cam, ChunkTier::Continuous, 111, 110, 1),
                row(other, ChunkTier::Pending, 7, 7, 2),
            ]
        );

        // Chunk 0 held twice over, and all of the event footage.
        for second in [30, 30, 210] {
            let at = base + SignedDuration::from_secs(second);
            holds
                .create(&Hold {
                    id: HoldId::new(),
                    camera_id: cam,
                    review_item_id: None,
                    from: at,
                    to: Some(at),
                    created_by: "user:a".into(),
                    created_at: base,
                })
                .await
                .unwrap();
        }
        assert_eq!(
            usage().await,
            [
                TierUsage {
                    held_bytes: 1_000,
                    oldest_unheld_at: None,
                    ..row(cam, ChunkTier::Event, 1_000, 0, 4)
                },
                TierUsage {
                    held_bytes: 1,
                    ..row(cam, ChunkTier::Continuous, 111, 110, 2)
                },
                row(other, ChunkTier::Pending, 7, 7, 2),
            ]
        );
    }

    /// Eviction's feed crosses cameras: whatever is not an event goes by
    /// age, a chunk awaiting its tier among it, then the events by age.
    async fn eviction_lists_every_cameras_events_last(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let (_, other, other_rec) = setup(pool.clone()).await;
        let repo = SqlxChunkRepo::new(pool);
        let base = Timestamp::now() - SignedDuration::from_hours(1);
        let min = |m: i64| base + SignedDuration::from_mins(m);
        let (a, b) = ((cam, rec), (other, other_rec));
        for (of, n, tier) in [
            (a, 0u32, ChunkTier::Event),
            (b, 1, ChunkTier::Continuous),
            (a, 2, ChunkTier::Pending),
            (b, 3, ChunkTier::Event),
            (b, 4, ChunkTier::Discard),
            (a, 5, ChunkTier::Continuous),
        ] {
            let c = sealed(&repo, of, n, min(i64::from(n)), 10, false).await;
            repo.set_tier(&c.storage_key, tier).await.unwrap();
        }
        repo.open(&chunk(cam, rec, 9, min(-9))).await.unwrap();
        let listed = repo.list_eviction_candidates(10).await.unwrap();
        let order: Vec<_> = listed.iter().map(|c| c.started_at).collect();
        assert_eq!(order, [1, 2, 4, 5, 0, 3].map(min));
        assert_eq!(repo.list_eviction_candidates(2).await.unwrap(), listed[..2]);
        assert_eq!(repo.sealed_bytes().await.unwrap(), 60, "never the open one");
    }

    /// The write-rate reading: chunks by when they end, spans by when they
    /// start, nothing for a camera that sealed nothing.
    async fn writes_are_summed_by_camera_over_chunk_ends(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let (_, other, other_rec) = setup(pool.clone()).await;
        let repo = SqlxChunkRepo::new(pool);
        assert_eq!(repo.sealed_bytes().await.unwrap(), 0);
        let base = Timestamp::now() - SignedDuration::from_hours(1);
        let min = |m: i64| base + SignedDuration::from_mins(m);
        // Each a minute long: the first ends as the span opens, the last
        // after it closes.
        let mut c = Vec::new();
        for n in 0..4u32 {
            c.push(sealed(&repo, (cam, rec), n, min(i64::from(n)), 1 << n, false).await);
        }
        sealed(&repo, (other, other_rec), 0, min(-30), 100, false).await;
        repo.open(&chunk(cam, rec, 9, min(2))).await.unwrap();
        let writes = repo
            .writes_between(c[0].ended_at, c[2].ended_at)
            .await
            .unwrap();
        assert_eq!(
            writes,
            [CameraWrites {
                camera_id: cam,
                chunks: 2,
                bytes: 0b110,
                started_at: c[1].started_at,
                ended_at: c[2].ended_at,
            }]
        );
    }

    /// The feed is read every minute on a full disk, so it walks its index
    /// in order (migration 0023), however many event chunks are older than
    /// the footage it wants.
    #[tokio::test]
    async fn the_eviction_feed_is_read_in_index_order() {
        let db = crate::testing::TestDb::sqlite().await;
        let pool = &db.pool;
        let plan = |sql: &'static str| async move {
            sqlx::query(sql)
                .bind(SqlTimestamp(Timestamp::now()))
                .fetch_all(pool.sqlite())
                .await
                .unwrap()
                .iter()
                .map(|row| sqlx::Row::get::<String, _>(row, "detail"))
                .collect::<Vec<_>>()
                .join("; ")
        };
        let feed = plan(concat!(
            "EXPLAIN QUERY PLAN SELECT * FROM chunks WHERE state = 'sealed' AND NOT ",
            held_chunk!("$1"),
            " ORDER BY CASE WHEN tier = 'event' THEN 1 ELSE 0 END ASC, ended_at ASC LIMIT 2"
        ))
        .await;
        assert!(feed.contains("idx_chunks_eviction"), "{feed}");
        assert!(!feed.contains("TEMP B-TREE"), "{feed}");
        let total = plan(
            "EXPLAIN QUERY PLAN SELECT SUM(size_bytes), $1 FROM chunks WHERE state = 'sealed'",
        )
        .await;
        assert!(
            total.contains("COVERING INDEX idx_chunks_eviction"),
            "{total}"
        );
    }

    /// A hold takes each chunk it touches out of every feed retention
    /// deletes from, while it is still tiered and counted. It holds on its
    /// own camera only, an open review item's to no end, an export's until
    /// its lease ends.
    async fn held_chunks_leave_every_deletion_feed(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let (_, other, other_rec) = setup(pool.clone()).await;
        let repo = SqlxChunkRepo::new(pool.clone());
        let holds = SqlxHoldRepo::new(pool.clone());
        let now = Timestamp::now();
        let base = now - SignedDuration::from_hours(1);
        let min = |m: i64| base + SignedDuration::from_mins(m);
        // Chunk n spans [2n, 2n + 1], so no two touch.
        let mut c = Vec::new();
        for n in 0..5u32 {
            c.push(sealed(&repo, (cam, rec), n, min(i64::from(n) * 2), 1, false).await);
        }
        let elsewhere = sealed(&repo, (other, other_rec), 0, min(2), 1, false).await;

        // What each feed lists of the camera's chunks, which must agree.
        let free = || {
            let (repo, c) = (repo.clone(), c.clone());
            async move {
                let of = |listed: Vec<Chunk>| -> Vec<bool> {
                    c.iter()
                        .map(|c| listed.iter().any(|l| l.storage_key == c.storage_key))
                        .collect()
                };
                for c in &c {
                    repo.set_tier(&c.storage_key, ChunkTier::Pending)
                        .await
                        .unwrap();
                }
                let tiering = repo
                    .list_sealed_in_tier(cam, ChunkTier::Pending, now, 10)
                    .await
                    .unwrap();
                assert_eq!(of(tiering), [true; 5], "every chunk is tiered");
                for c in &c {
                    repo.set_tier(&c.storage_key, ChunkTier::Continuous)
                        .await
                        .unwrap();
                }
                assert_eq!(repo.tiered_bytes(cam).await.unwrap(), 5);
                assert_eq!(repo.sealed_bytes().await.unwrap(), 6, "and elsewhere's");
                let evictable = of(repo.list_eviction_candidates(10).await.unwrap());
                let expired = repo
                    .list_sealed_in_tier(cam, ChunkTier::Continuous, now, 10)
                    .await
                    .unwrap();
                assert_eq!(of(expired), evictable);
                let held = evictable.iter().filter(|free| !**free).count() as u64;
                assert_eq!(repo.held_bytes().await.unwrap(), held);
                let quota = repo.list_quota_candidates(cam, 10).await.unwrap();
                assert_eq!(of(quota), evictable);
                for (c, &free) in c.iter().zip(&evictable) {
                    assert_eq!(repo.is_held(&c.storage_key).await.unwrap(), !free);
                }
                evictable
            }
        };
        assert_eq!(free().await, [true; 5]);

        // From inside chunk 1 to the instant chunk 2 starts.
        let secs = SignedDuration::from_secs;
        let range = Hold {
            id: HoldId::new(),
            camera_id: cam,
            review_item_id: None,
            from: min(2) + secs(30),
            to: Some(min(4)),
            created_by: "user:a".into(),
            created_at: now,
        };
        holds.create(&range).await.unwrap();
        assert_eq!(free().await, [true, false, false, true, true]);
        assert!(!repo.is_held(&elsewhere.storage_key).await.unwrap());
        assert!(!repo.is_held("nope").await.unwrap());

        let mut item = ReviewItemRow {
            id: ReviewItemId::new(),
            camera_id: cam,
            severity: ReviewSeverity::Alert,
            started_at: min(6) + secs(30),
            ended_at: None,
            labels: Vec::new(),
            label_scores: std::collections::BTreeMap::new(),
            zones: Vec::new(),
            recording_id: None,
            segment_id: None,
            acknowledged_at: None,
            bookmarked_at: None,
            false_positive_at: Some(now),
        };
        let reviews = SqlxReviewRepo::new(pool);
        reviews.upsert(&item).await.unwrap();
        let held_item = Hold {
            id: HoldId::new(),
            review_item_id: Some(item.id),
            ..range.clone()
        };
        holds.create(&held_item).await.unwrap();
        assert_eq!(free().await, [true, false, false, false, false]);
        item.ended_at = Some(min(6) + secs(40));
        reviews.upsert(&item).await.unwrap();
        assert_eq!(free().await, [true, false, false, false, true]);

        // Releasing one leaves the other.
        holds.delete(range.id).await.unwrap();
        assert_eq!(free().await, [true, true, true, false, true]);
        holds.delete(held_item.id).await.unwrap();

        let export = ExportId::new();
        let clip = ClipRange {
            camera_id: cam,
            from: min(0),
            to: min(1),
        };
        let hour = SignedDuration::from_hours(1);
        holds
            .hold_export(export, clip, "user:a", now + hour)
            .await
            .unwrap();
        assert_eq!(free().await, [false, true, true, true, true]);
        holds.renew_exports(&[export], now - hour).await.unwrap();
        assert_eq!(free().await, [true; 5], "the lease lapsed");
        holds.renew_exports(&[export], now + hour).await.unwrap();
        assert_eq!(free().await, [false, true, true, true, true]);
        holds.release_export(export).await.unwrap();
        assert_eq!(free().await, [true; 5]);
    }

    /// Deleting a chunk deletes its fragment rows with it.
    async fn delete_cascades_to_the_fragment_index(pool: Pool) {
        let (pool, cam, rec) = setup(pool).await;
        let repo = SqlxChunkRepo::new(pool.clone());
        let segments = SqlxSegmentRepo::new(pool);
        let c = chunk(cam, rec, 0, Timestamp::now());
        repo.open(&c).await.unwrap();
        for (sequence, offset) in [(0u64, 0u64), (1, 100)] {
            segments
                .insert(&Segment {
                    id: SegmentId::new(),
                    recording_id: rec,
                    camera_id: cam,
                    sequence,
                    started_at: Timestamp::now(),
                    duration_seconds: 2.0,
                    size_bytes: 100,
                    storage_key: c.storage_key.clone(),
                    byte_offset: offset,
                    content_type: "video/iso.segment".into(),
                    is_keyframe_aligned: true,
                })
                .await
                .unwrap();
        }
        assert_eq!(
            segments.list_for_chunk(&c.storage_key).await.unwrap().len(),
            2
        );
        repo.delete(&c.storage_key).await.unwrap();
        assert!(repo.get(&c.storage_key).await.unwrap().is_none());
        assert!(
            segments
                .list_for_chunk(&c.storage_key)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
