//! The SQL behind [`ChunkRepo`].

use async_trait::async_trait;
use falcon_core::CameraId;
use jiff::Timestamp;
use tracing::instrument;

use super::rows::{row_to_chunk, row_to_usage, row_to_writes};
use super::{
    CameraWrites, ChunkFootage, ChunkRepo, ChunkWriter, OpenChunk, SqlxChunkRepo, TierUsage,
};
use crate::error::DbError;
use crate::pool::on_pool;
use crate::repositories::camera_lease::on_clock;
use crate::repositories::hold::held_chunk;
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{Chunk, ChunkTier, DeletionReason, FootageDeletion};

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

    #[instrument(skip(self), fields(key))]
    async fn footage(&self, key: &str) -> Result<Option<ChunkFootage>, DbError> {
        self.read_footage(key).await
    }

    #[instrument(skip(self, footage), fields(key = %footage.chunk.storage_key))]
    async fn restore(&self, footage: &ChunkFootage) -> Result<bool, DbError> {
        self.write_footage(footage).await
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
    async fn delete(&self, key: &str, reason: Option<DeletionReason>) -> Result<(), DbError> {
        self.delete_with_activity(key, reason).await
    }

    #[instrument(skip(self), fields(camera_id = %camera_id))]
    async fn deletions(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FootageDeletion>, DbError> {
        self.deletions_between(camera_id, from, to, limit, offset)
            .await
    }
}
