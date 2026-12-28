//! Deleting a chunk, and the activity only its footage explained.

use falcon_core::{ActivityBucketRow, CameraId};
use jiff::Timestamp;

use super::SqlxChunkRepo;
use super::rows::row_to_deletion;
use crate::error::DbError;
use crate::pool::on_pool;
use crate::repositories::activity::{DELETE_RUN_SQL, FOOTAGE_SQL, Footage, runs};
use crate::row::DbRow;
use crate::time::SqlTimestamp;
use crate::types::{DeletionReason, FootageDeletion};

const HOUR_SECONDS: i64 = 3_600;

impl SqlxChunkRepo {
    /// Delete the chunk at `key` with the activity buckets no footage is
    /// left for, and keep that it was deleted for `reason`, in one
    /// transaction.
    pub(super) async fn delete_with_activity(
        &self,
        key: &str,
        reason: Option<DeletionReason>,
    ) -> Result<(), DbError> {
        on_pool!(self.pool, |p| {
            let mut tx = p.begin().await?;
            let gone = sqlx::query(
                "DELETE FROM chunks WHERE storage_key = $1 RETURNING camera_id, started_at, ended_at, \
                 size_bytes",
            )
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(gone) = gone {
                let camera: String = gone.column("camera_id")?;
                let started_at = gone.column::<SqlTimestamp>("started_at")?.0;
                let ended_at = gone.column::<SqlTimestamp>("ended_at")?.0;
                if let Some(reason) = reason {
                    sqlx::query(
                        "INSERT INTO footage_deletions AS d
                         (camera_id, hour, reason, started_at, ended_at, chunks, size_bytes,
                          deleted_at)
                         VALUES ($1, $2, $3, $4, $5, 1, $6, $7)
                         ON CONFLICT (camera_id, hour, reason) DO UPDATE SET
                           started_at = CASE WHEN excluded.started_at < d.started_at
                             THEN excluded.started_at ELSE d.started_at END,
                           ended_at = CASE WHEN excluded.ended_at > d.ended_at
                             THEN excluded.ended_at ELSE d.ended_at END,
                           chunks = d.chunks + 1,
                           size_bytes = d.size_bytes + excluded.size_bytes,
                           deleted_at = excluded.deleted_at",
                    )
                    .bind(&camera)
                    .bind(started_at.as_second().div_euclid(HOUR_SECONDS))
                    .bind(reason.as_str())
                    .bind(SqlTimestamp(started_at))
                    .bind(SqlTimestamp(ended_at))
                    .bind(gone.column::<i64>("size_bytes")?)
                    .bind(SqlTimestamp(Timestamp::now()))
                    .execute(&mut *tx)
                    .await?;
                }
                let first = ActivityBucketRow::index(started_at);
                let last = ActivityBucketRow::index(ended_at);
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

    pub(super) async fn deletions_between(
        &self,
        camera_id: CameraId,
        from: Timestamp,
        to: Timestamp,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<FootageDeletion>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT camera_id, reason, started_at, ended_at, chunks, size_bytes, deleted_at
             FROM footage_deletions
             WHERE camera_id = $1 AND started_at < $3 AND ended_at > $2
             ORDER BY hour, reason LIMIT $4 OFFSET $5"
        )
        .bind(camera_id.to_string())
        .bind(SqlTimestamp(from))
        .bind(SqlTimestamp(to))
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_deletion)
        .collect())
    }
}
