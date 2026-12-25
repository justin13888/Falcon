//! A chunk with every row it needs to play: what its own index holds, and
//! what taking one back in writes (adr/0087).

use sqlx::error::ErrorKind;

use super::{ChunkFootage, ChunkRepo as _, SqlxChunkRepo};
use crate::error::DbError;
use crate::pool::on_pool;
use crate::repositories::recording::{RecordingRepo as _, SqlxRecordingRepo};
use crate::repositories::segment::{SegmentRepo as _, SqlxSegmentRepo};
use crate::time::SqlTimestamp;

/// A row's insert failing: its camera is gone, or another row is in its
/// place.
fn insert_error(footage: &ChunkFootage, e: sqlx::Error) -> DbError {
    match &e {
        sqlx::Error::Database(db) if db.kind() == ErrorKind::ForeignKeyViolation => {
            DbError::NotFound {
                entity: "camera",
                id: footage.chunk.camera_id.to_string(),
            }
        }
        _ => DbError::from_sqlx("chunk", footage.chunk.storage_key.clone(), e),
    }
}

impl SqlxChunkRepo {
    pub(super) async fn read_footage(&self, key: &str) -> Result<Option<ChunkFootage>, DbError> {
        let Some(chunk) = self.get(key).await? else {
            return Ok(None);
        };
        let recordings = SqlxRecordingRepo::new(self.pool.clone());
        // Gone with its chunks since, when its camera was deleted.
        let Some(recording) = recordings.get(chunk.recording_id).await? else {
            return Ok(None);
        };
        let segments = SqlxSegmentRepo::new(self.pool.clone());
        Ok(Some(ChunkFootage {
            recording,
            segments: segments.list_for_chunk(key).await?,
            chunk,
        }))
    }

    pub(super) async fn write_footage(&self, footage: &ChunkFootage) -> Result<bool, DbError> {
        let ChunkFootage {
            recording,
            chunk,
            segments,
        } = footage;
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            sqlx::query(
                "INSERT INTO recordings
                     (id, camera_id, started_at, ended_at, status, init_storage_key)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (id) DO UPDATE SET
                     ended_at = CASE WHEN recordings.ended_at < excluded.ended_at
                         THEN excluded.ended_at ELSE recordings.ended_at END,
                     init_storage_key =
                         COALESCE(recordings.init_storage_key, excluded.init_storage_key)",
            )
            .bind(recording.id.to_string())
            .bind(recording.camera_id.to_string())
            .bind(SqlTimestamp(recording.started_at))
            .bind(recording.ended_at.map(SqlTimestamp))
            .bind(recording.status.as_str())
            .bind(&recording.init_storage_key)
            .execute(&mut *tx)
            .await
            .map_err(|e| insert_error(footage, e))?;
            let written = sqlx::query(
                "INSERT INTO chunks
                     (storage_key, recording_id, camera_id, started_at, ended_at, size_bytes,
                      state, motion, tier)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT (storage_key) DO UPDATE SET
                     ended_at = excluded.ended_at, size_bytes = excluded.size_bytes,
                     state = excluded.state, motion = excluded.motion, tier = excluded.tier
                 WHERE chunks.state = 'open'",
            )
            .bind(&chunk.storage_key)
            .bind(chunk.recording_id.to_string())
            .bind(chunk.camera_id.to_string())
            .bind(SqlTimestamp(chunk.started_at))
            .bind(SqlTimestamp(chunk.ended_at))
            .bind(i64::try_from(chunk.size_bytes).unwrap_or(i64::MAX))
            .bind(chunk.state.as_str())
            .bind(chunk.motion)
            .bind(chunk.tier.as_str())
            .execute(&mut *tx)
            .await
            .map_err(|e| insert_error(footage, e))?
            .rows_affected();
            if written == 0 {
                return Ok(false);
            }
            // An open chunk's rows are those of its first fragments.
            sqlx::query("DELETE FROM segments WHERE storage_key = $1")
                .bind(&chunk.storage_key)
                .execute(&mut *tx)
                .await?;
            for segment in segments {
                sqlx::query(crate::repositories::segment::INSERT)
                    .bind(segment.id.to_string())
                    .bind(segment.recording_id.to_string())
                    .bind(segment.camera_id.to_string())
                    .bind(i64::try_from(segment.sequence).unwrap_or(i64::MAX))
                    .bind(SqlTimestamp(segment.started_at))
                    .bind(segment.duration_seconds)
                    .bind(i64::try_from(segment.size_bytes).unwrap_or(i64::MAX))
                    .bind(&segment.storage_key)
                    .bind(i64::try_from(segment.byte_offset).unwrap_or(i64::MAX))
                    .bind(&segment.content_type)
                    .bind(segment.is_keyframe_aligned)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| insert_error(footage, e))?;
            }
            tx.commit().await?;
        });
        Ok(true)
    }
}
