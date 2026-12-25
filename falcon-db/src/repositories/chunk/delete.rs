//! Deleting a chunk, and the activity only its footage explained.

use falcon_core::ActivityBucketRow;

use super::SqlxChunkRepo;
use crate::error::DbError;
use crate::pool::on_pool;
use crate::repositories::activity::{DELETE_RUN_SQL, FOOTAGE_SQL, Footage, runs};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

impl SqlxChunkRepo {
    /// Delete the chunk at `key` with the activity buckets no footage is
    /// left for, in one transaction.
    pub(super) async fn delete_with_activity(&self, key: &str) -> Result<(), DbError> {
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
