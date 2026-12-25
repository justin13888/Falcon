//! The SQL behind [`ReplicationRepo`].

use async_trait::async_trait;
use falcon_core::ReplicaBacklog;
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use super::rows::{invalid, row_to_backlog, row_to_object, row_to_status, row_to_task};
use super::{ReplicationOp, ReplicationRepo, ReplicationStatus, ReplicationTask};
use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::time::SqlTimestamp;

#[derive(Debug, Clone)]
pub struct SqlxReplicationRepo {
    pool: Pool,
}

impl SqlxReplicationRepo {
    #[must_use]
    pub fn new(pool: Pool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ReplicationRepo for SqlxReplicationRepo {
    #[instrument(skip(self))]
    async fn set_targets(&self, targets: &[String], now: Timestamp) -> Result<(), DbError> {
        let known: Vec<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT target FROM replication_targets"
        )
        .fetch_all(p)
        .await?);
        for gone in known.iter().filter(|known| !targets.contains(known)) {
            on_pool!(self.pool, |p| sqlx::query(
                "DELETE FROM replication_targets WHERE target = $1"
            )
            .bind(gone)
            .execute(p)
            .await?
            .rows_affected());
        }
        for target in targets {
            on_pool!(self.pool, |p| sqlx::query(
                "INSERT INTO replication_targets (target, created_at) VALUES ($1, $2)
                 ON CONFLICT (target) DO NOTHING"
            )
            .bind(target)
            .bind(SqlTimestamp(now))
            .execute(p)
            .await?
            .rows_affected());
        }
        Ok(())
    }

    #[instrument(skip(self), fields(op = op.as_str()))]
    async fn enqueue(&self, key: &str, op: ReplicationOp, now: Timestamp) -> Result<(), DbError> {
        // One statement, so every target is owed it or none is. `WHERE` is
        // what lets SQLite tell the upsert from a join.
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO replication_tasks
                 (target, storage_key, op, backfill, queued_at, next_attempt_at)
             SELECT target, $1, $2, $3, $4, $4 FROM replication_targets WHERE 1 = 1
             ON CONFLICT (target, storage_key) DO UPDATE SET
                 op = excluded.op, backfill = excluded.backfill,
                 queued_at = excluded.queued_at, attempts = 0, last_error = NULL,
                 version = replication_tasks.version + 1"
        )
        .bind(key)
        .bind(op.as_str())
        .bind(false)
        .bind(SqlTimestamp(now))
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self, keys), fields(keys = keys.len()))]
    async fn enqueue_backfill(
        &self,
        target: &str,
        keys: &[String],
        now: Timestamp,
    ) -> Result<(), DbError> {
        for key in keys {
            on_pool!(self.pool, |p| sqlx::query(
                "INSERT INTO replication_tasks
                     (target, storage_key, op, backfill, queued_at, next_attempt_at)
                 VALUES ($1, $2, 'copy', $3, $4, $4)
                 ON CONFLICT (target, storage_key) DO NOTHING"
            )
            .bind(target)
            .bind(key)
            .bind(true)
            .bind(SqlTimestamp(now))
            .execute(p)
            .await?
            .rows_affected());
        }
        Ok(())
    }

    #[instrument(skip(self))]
    async fn due(
        &self,
        target: &str,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<ReplicationTask>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT target, storage_key, op, backfill, queued_at, next_attempt_at,
                    attempts, version
             FROM replication_tasks WHERE target = $1 AND next_attempt_at <= $2
             ORDER BY backfill, next_attempt_at, storage_key LIMIT $3"
        )
        .bind(target)
        .bind(SqlTimestamp(now))
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_task)
        .collect())
    }

    #[instrument(skip(self, task), fields(target = %task.target, key = %task.storage_key))]
    async fn claim(
        &self,
        task: &ReplicationTask,
        lease_until: Timestamp,
    ) -> Result<Option<ReplicationTask>, DbError> {
        let claimed = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE replication_tasks SET next_attempt_at = $1
             WHERE target = $2 AND storage_key = $3 AND version = $4
               AND next_attempt_at = $5"
        )
        .bind(SqlTimestamp(lease_until))
        .bind(&task.target)
        .bind(&task.storage_key)
        .bind(task.version)
        .bind(SqlTimestamp(task.next_attempt_at))
        .execute(p)
        .await?
        .rows_affected());
        Ok((claimed == 1).then(|| ReplicationTask {
            next_attempt_at: lease_until,
            ..task.clone()
        }))
    }

    #[instrument(skip(self, claimed), fields(target = %claimed.target, key = %claimed.storage_key))]
    async fn complete(&self, claimed: &ReplicationTask) -> Result<bool, DbError> {
        let dropped = on_pool!(self.pool, |p| sqlx::query(
            "DELETE FROM replication_tasks
             WHERE target = $1 AND storage_key = $2 AND version = $3
               AND next_attempt_at = $4"
        )
        .bind(&claimed.target)
        .bind(&claimed.storage_key)
        .bind(claimed.version)
        .bind(SqlTimestamp(claimed.next_attempt_at))
        .execute(p)
        .await?
        .rows_affected());
        Ok(dropped == 1)
    }

    #[instrument(skip(self, claimed, error), fields(target = %claimed.target, key = %claimed.storage_key))]
    async fn retry(
        &self,
        claimed: &ReplicationTask,
        retry_at: Timestamp,
        error: &str,
    ) -> Result<bool, DbError> {
        let updated = on_pool!(self.pool, |p| sqlx::query(
            "UPDATE replication_tasks
             SET next_attempt_at = $1, attempts = attempts + 1, last_error = $2
             WHERE target = $3 AND storage_key = $4 AND version = $5
               AND next_attempt_at = $6"
        )
        .bind(SqlTimestamp(retry_at))
        .bind(error)
        .bind(&claimed.target)
        .bind(&claimed.storage_key)
        .bind(claimed.version)
        .bind(SqlTimestamp(claimed.next_attempt_at))
        .execute(p)
        .await?
        .rows_affected());
        Ok(updated == 1)
    }

    #[instrument(skip(self, claimed), fields(target = %claimed.target, key = %claimed.storage_key))]
    async fn release(&self, claimed: &ReplicationTask, at: Timestamp) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "UPDATE replication_tasks SET next_attempt_at = $1
             WHERE target = $2 AND storage_key = $3 AND next_attempt_at = $4"
        )
        .bind(SqlTimestamp(at))
        .bind(&claimed.target)
        .bind(&claimed.storage_key)
        .bind(SqlTimestamp(claimed.next_attempt_at))
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self))]
    async fn status(&self, target: &str) -> Result<ReplicationStatus, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT COUNT(*) AS pending,
                    COUNT(CASE WHEN op = 'delete' THEN 1 END) AS deletes,
                    MIN(queued_at) AS oldest_queued_at
             FROM replication_tasks WHERE target = $1"
        )
        .bind(target)
        .fetch_one(p)
        .await
        .map(|row| row_to_status(&row))?)
    }

    #[instrument(skip(self))]
    async fn backlogs(&self) -> Result<Vec<ReplicaBacklog>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT target, MIN(queued_at) AS oldest_queued_at
             FROM replication_tasks WHERE backfill = FALSE
             GROUP BY target ORDER BY target"
        )
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_backlog)
        .collect())
    }

    #[instrument(skip(self))]
    async fn owed(&self, target: &str, key: &str) -> Result<Option<ReplicationOp>, DbError> {
        let owed: Option<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT op FROM replication_tasks WHERE target = $1 AND storage_key = $2"
        )
        .bind(target)
        .bind(key)
        .fetch_optional(p)
        .await?);
        owed.map(|op| ReplicationOp::parse(&op).ok_or_else(|| invalid(format!("operation {op:?}"))))
            .transpose()
    }

    #[instrument(skip(self))]
    async fn backfill_due(&self, target: &str) -> Result<Option<Uuid>, DbError> {
        let store: Option<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT s.id FROM replication_targets t JOIN stores s ON s.location = t.target
             WHERE t.target = $1 AND s.open_sequence IS NOT NULL
               AND (t.store_id IS NULL OR t.store_id <> s.id)"
        )
        .bind(target)
        .fetch_optional(p)
        .await?);
        store
            .map(|id| Uuid::parse_str(&id).map_err(|e| invalid(format!("store id {id:?}: {e}"))))
            .transpose()
    }

    #[instrument(skip(self))]
    async fn backfill_media(
        &self,
        target: &str,
        after: &str,
        limit: u32,
        now: Timestamp,
    ) -> Result<Option<String>, DbError> {
        let last: Option<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            // Each table's page is cut on its own index before they merge.
            "SELECT MAX(storage_key) FROM (
                 SELECT storage_key FROM (
                     SELECT storage_key FROM chunks
                     WHERE state = 'sealed' AND storage_key > $1
                     ORDER BY storage_key LIMIT $2
                 ) AS chunk_page
                 UNION ALL
                 SELECT storage_key FROM (
                     SELECT storage_key FROM stills WHERE storage_key > $1
                     ORDER BY storage_key LIMIT $2
                 ) AS still_page
                 ORDER BY storage_key LIMIT $2
             ) AS page"
        )
        .bind(after)
        .bind(i64::from(limit))
        .fetch_one(p)
        .await?);
        let Some(last) = last else {
            return Ok(None);
        };
        on_pool!(self.pool, |p| sqlx::query(
            "INSERT INTO replication_tasks
                 (target, storage_key, op, backfill, queued_at, next_attempt_at)
             SELECT $1, storage_key, 'copy', $2, $3, $3 FROM (
                 SELECT storage_key FROM chunks WHERE state = 'sealed'
                 UNION ALL
                 SELECT storage_key FROM stills
             ) AS stored
             WHERE storage_key > $4 AND storage_key <= $5
             ON CONFLICT (target, storage_key) DO NOTHING"
        )
        .bind(target)
        .bind(true)
        .bind(SqlTimestamp(now))
        .bind(after)
        .bind(&last)
        .execute(p)
        .await?
        .rows_affected());
        Ok(Some(last))
    }

    #[instrument(skip(self))]
    async fn finish_backfill(&self, target: &str, store: Uuid) -> Result<(), DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "UPDATE replication_targets SET store_id = $1 WHERE target = $2"
        )
        .bind(store.to_string())
        .bind(target)
        .execute(p)
        .await?
        .rows_affected());
        Ok(())
    }

    #[instrument(skip(self))]
    async fn sealed_chunks(&self, after: &str, limit: u32) -> Result<Vec<(String, u64)>, DbError> {
        on_pool!(self.pool, |p| sqlx::query(
            "SELECT storage_key, size_bytes FROM chunks
             WHERE state = 'sealed' AND storage_key > $1 ORDER BY storage_key LIMIT $2"
        )
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?
        .iter()
        .map(row_to_object)
        .collect())
    }

    #[instrument(skip(self))]
    async fn stills(&self, after: &str, limit: u32) -> Result<Vec<String>, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT storage_key FROM stills
             WHERE storage_key > $1 ORDER BY storage_key LIMIT $2"
        )
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(p)
        .await?))
    }

    #[instrument(skip(self))]
    async fn init_segments(&self) -> Result<Vec<String>, DbError> {
        Ok(on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT init_storage_key FROM recordings
             WHERE init_storage_key IS NOT NULL ORDER BY init_storage_key"
        )
        .fetch_all(p)
        .await?))
    }

    #[instrument(skip(self))]
    async fn last_chunk_started_at(&self) -> Result<Option<Timestamp>, DbError> {
        let last: Option<SqlTimestamp> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT MAX(started_at) FROM chunks"
        )
        .fetch_one(p)
        .await?);
        Ok(last.map(|at| at.0))
    }
}
