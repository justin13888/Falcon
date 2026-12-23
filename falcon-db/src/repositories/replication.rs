//! The replication outbox (adr/0063): what each off-site target is still
//! owed. A task stays until its target has the copy, or no longer has the
//! object, so an outage or a restart loses nothing.

use async_trait::async_trait;
use falcon_core::ReplicaBacklog;
use jiff::Timestamp;
use tracing::instrument;
use uuid::Uuid;

use crate::error::DbError;
use crate::pool::{Pool, on_pool};
use crate::row::DbRow;
use crate::time::SqlTimestamp;

const E: &str = "replication_task";

/// What a target must do with an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplicationOp {
    Copy,
    Delete,
}

impl ReplicationOp {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Delete => "delete",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "copy" => Self::Copy,
            "delete" => Self::Delete,
            _ => return None,
        })
    }
}

/// One operation a target is owed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicationTask {
    /// The target's store location.
    pub target: String,
    pub storage_key: String,
    pub op: ReplicationOp,
    /// Owed from before the target was one; live work goes ahead of it.
    pub backfill: bool,
    pub queued_at: Timestamp,
    /// When it is due; on a claimed task, when the claim's lease ends.
    pub next_attempt_at: Timestamp,
    pub attempts: u32,
    /// Grows each time a newer operation replaces this one.
    pub version: i64,
}

/// How far behind a target is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplicationStatus {
    pub copies: u64,
    pub deletes: u64,
    /// When the oldest operation still owed was queued.
    pub oldest_queued_at: Option<Timestamp>,
}

#[cfg_attr(any(test, feature = "mocks"), mockall::automock)]
#[async_trait]
pub trait ReplicationRepo: Send + Sync + 'static {
    /// Make `targets` the targets, by location. One no longer named is
    /// dropped with everything it was owed; a new one is owed every object
    /// stored from now on.
    async fn set_targets(&self, targets: &[String], now: Timestamp) -> Result<(), DbError>;
    /// Owe `op` on `key` to every target, replacing what each was owed for
    /// that object. An attempt already running keeps its lease, so the new
    /// operation starts only once that one is over.
    async fn enqueue(&self, key: &str, op: ReplicationOp, now: Timestamp) -> Result<(), DbError>;
    /// Owe `target` a backfill copy of each of `keys` it is owed nothing for.
    async fn enqueue_backfill(
        &self,
        target: &str,
        keys: &[String],
        now: Timestamp,
    ) -> Result<(), DbError>;
    /// Up to `limit` of `target`'s tasks due at `now`: live ones before
    /// backfill, then longest due first.
    async fn due(
        &self,
        target: &str,
        now: Timestamp,
        limit: u32,
    ) -> Result<Vec<ReplicationTask>, DbError>;
    /// Lease `task` until `lease_until`. Returns the leased task, or `None`
    /// when it changed since it was read: another process took it, or a
    /// newer operation replaced it.
    async fn claim(
        &self,
        task: &ReplicationTask,
        lease_until: Timestamp,
    ) -> Result<Option<ReplicationTask>, DbError>;
    /// Drop a claimed task that is done. Returns `false`, dropping nothing,
    /// when a newer operation replaced it.
    async fn complete(&self, claimed: &ReplicationTask) -> Result<bool, DbError>;
    /// Record a failed attempt at a claimed task, due again at `retry_at`.
    /// Returns `false`, changing nothing, when a newer operation replaced it.
    async fn retry(
        &self,
        claimed: &ReplicationTask,
        retry_at: Timestamp,
        error: &str,
    ) -> Result<bool, DbError>;
    /// Give up the lease of a claimed task, making whatever is now owed for
    /// its object due at `at`.
    async fn release(&self, claimed: &ReplicationTask, at: Timestamp) -> Result<(), DbError>;
    /// What `target` is still owed.
    async fn status(&self, target: &str) -> Result<ReplicationStatus, DbError>;
    /// The oldest live operation each target is still owed, by target. One
    /// owed nothing, or only a backfill, is left out.
    async fn backlogs(&self) -> Result<Vec<ReplicaBacklog>, DbError>;
    /// Whether `target` is still owed anything for `key`.
    async fn is_owed(&self, target: &str, key: &str) -> Result<bool, DbError>;
    /// The store at `target` when its backfill has not covered that store:
    /// a new target, or one whose store was replaced. `None` until the store
    /// has been opened (adr/0061).
    async fn backfill_due(&self, target: &str) -> Result<Option<Uuid>, DbError>;
    /// Owe `target` a copy of the next `limit` sealed chunks and still
    /// frames after `after` in key order, skipping those it is already owed something for.
    /// Returns the last key looked at, or `None` when there was none.
    async fn backfill_media(
        &self,
        target: &str,
        after: &str,
        limit: u32,
        now: Timestamp,
    ) -> Result<Option<String>, DbError>;
    /// Record that `target`'s backfill covers `store`.
    async fn finish_backfill(&self, target: &str, store: Uuid) -> Result<(), DbError>;
    /// The next `limit` sealed chunks after `after` in key order, with their
    /// sizes: what a target must hold.
    async fn sealed_chunks(&self, after: &str, limit: u32) -> Result<Vec<(String, u64)>, DbError>;
    /// The keys of the next `limit` still frames after `after`, in order.
    /// Their rows hold the JPEG's size, not the stored object's.
    async fn stills(&self, after: &str, limit: u32) -> Result<Vec<String>, DbError>;
    /// Every recording's stored init segment.
    async fn init_segments(&self) -> Result<Vec<String>, DbError>;
    /// When the newest chunk, sealed or open, began.
    async fn last_chunk_started_at(&self) -> Result<Option<Timestamp>, DbError>;
}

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
    async fn is_owed(&self, target: &str, key: &str) -> Result<bool, DbError> {
        let owed: Option<String> = on_pool!(self.pool, |p| sqlx::query_scalar(
            "SELECT op FROM replication_tasks WHERE target = $1 AND storage_key = $2"
        )
        .bind(target)
        .bind(key)
        .fetch_optional(p)
        .await?);
        Ok(owed.is_some())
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

fn invalid(detail: String) -> DbError {
    DbError::InvalidRow {
        entity: E,
        source: detail.into(),
    }
}

fn count(row: &impl DbRow, column: &str) -> Result<u64, DbError> {
    let value: i64 = row.column(column)?;
    Ok(u64::try_from(value).unwrap_or(0))
}

fn row_to_object(row: &impl DbRow) -> Result<(String, u64), DbError> {
    Ok((row.column("storage_key")?, count(row, "size_bytes")?))
}

fn row_to_status(row: &impl DbRow) -> Result<ReplicationStatus, DbError> {
    let pending = count(row, "pending")?;
    let deletes = count(row, "deletes")?;
    Ok(ReplicationStatus {
        copies: pending.saturating_sub(deletes),
        deletes,
        oldest_queued_at: row
            .column::<Option<SqlTimestamp>>("oldest_queued_at")?
            .map(|at| at.0),
    })
}

fn row_to_backlog(row: &impl DbRow) -> Result<ReplicaBacklog, DbError> {
    Ok(ReplicaBacklog {
        target: row.column("target")?,
        oldest_queued_at: row.column::<SqlTimestamp>("oldest_queued_at")?.0,
    })
}

fn row_to_task(row: &impl DbRow) -> Result<ReplicationTask, DbError> {
    let op: String = row.column("op")?;
    Ok(ReplicationTask {
        target: row.column("target")?,
        storage_key: row.column("storage_key")?,
        op: ReplicationOp::parse(&op).ok_or_else(|| invalid(format!("invalid op {op:?}")))?,
        backfill: row.column("backfill")?,
        queued_at: row.column::<SqlTimestamp>("queued_at")?.0,
        next_attempt_at: row.column::<SqlTimestamp>("next_attempt_at")?.0,
        attempts: u32::try_from(row.column::<i64>("attempts")?).unwrap_or(u32::MAX),
        version: row.column("version")?,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use falcon_core::{CameraId, CameraState, RecordingId, StillId, StillKind, StillRow};
    use jiff::SignedDuration;

    use super::*;
    use crate::repositories::camera::{CameraRepo, SqlxCameraRepo};
    use crate::repositories::chunk::{ChunkRepo, SqlxChunkRepo};
    use crate::repositories::recording::{RecordingRepo, SqlxRecordingRepo};
    use crate::repositories::still::{SqlxStillRepo, StillRepo};
    use crate::repositories::store_identity::{
        SqlxStoreIdentityRepo, StoreIdentityRepo, StoreOpenRow,
    };
    use crate::testing::contract_tests;
    use crate::types::{Camera, Chunk, ChunkState, ChunkTier};

    contract_tests!(
        every_target_is_owed_each_operation,
        one_of_two_claims_wins_and_completes,
        a_failed_attempt_is_due_again_later,
        a_delete_overtakes_the_copy_in_progress,
        live_work_goes_ahead_of_backfill,
        backlogs_leave_the_backfill_out,
        a_dropped_target_is_owed_nothing,
        a_backfill_covers_each_store_once,
        stored_objects_are_listed_in_pages,
    );

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_secs(second)
    }

    fn names(targets: &[&str]) -> Vec<String> {
        targets.iter().map(ToString::to_string).collect()
    }

    async fn repo(pool: Pool, targets: &[&str]) -> SqlxReplicationRepo {
        let repo = SqlxReplicationRepo::new(pool);
        repo.set_targets(&names(targets), at(0)).await.unwrap();
        repo
    }

    async fn only(repo: &SqlxReplicationRepo, target: &str, now: Timestamp) -> ReplicationTask {
        let mut due = repo.due(target, now, 10).await.unwrap();
        assert_eq!(due.len(), 1, "{due:?}");
        due.remove(0)
    }

    async fn every_target_is_owed_each_operation(pool: Pool) {
        let repo = repo(pool, &["a", "b"]).await;
        repo.enqueue("k", ReplicationOp::Copy, at(1)).await.unwrap();
        for target in ["a", "b"] {
            assert!(repo.due(target, at(0), 10).await.unwrap().is_empty());
            let task = only(&repo, target, at(1)).await;
            assert_eq!(
                (task.op, task.backfill, task.attempts, task.queued_at),
                (ReplicationOp::Copy, false, 0, at(1))
            );
            assert_eq!(
                repo.status(target).await.unwrap(),
                ReplicationStatus {
                    copies: 1,
                    deletes: 0,
                    oldest_queued_at: Some(at(1)),
                }
            );
        }
        // Naming the same targets again keeps what they are owed.
        repo.set_targets(&names(&["b", "a"]), at(2)).await.unwrap();
        only(&repo, "a", at(1)).await;
        assert_eq!(
            repo.status("nowhere").await.unwrap(),
            ReplicationStatus::default()
        );
    }

    /// Two workers that both read the task race to claim it: one wins, and
    /// it is not due again until the lease ends.
    async fn one_of_two_claims_wins_and_completes(pool: Pool) {
        let repo = repo(pool, &["a"]).await;
        repo.enqueue("k", ReplicationOp::Copy, at(0)).await.unwrap();
        let task = only(&repo, "a", at(0)).await;
        let claimed = repo.claim(&task, at(60)).await.unwrap().unwrap();
        assert_eq!(claimed.next_attempt_at, at(60));
        assert_eq!(repo.claim(&task, at(61)).await.unwrap(), None);
        assert!(repo.due("a", at(59), 10).await.unwrap().is_empty());
        assert!(repo.is_owed("a", "k").await.unwrap(), "owed until done");
        assert!(!repo.is_owed("a", "other").await.unwrap());
        // The lease ran out and another worker has it: the first settles
        // nothing.
        let again = only(&repo, "a", at(60)).await;
        let second = repo.claim(&again, at(120)).await.unwrap().unwrap();
        assert!(!repo.complete(&claimed).await.unwrap());
        assert!(!repo.retry(&claimed, at(61), "late").await.unwrap());
        assert!(repo.complete(&second).await.unwrap());
        assert_eq!(
            repo.status("a").await.unwrap(),
            ReplicationStatus::default()
        );
    }

    async fn a_failed_attempt_is_due_again_later(pool: Pool) {
        let repo = repo(pool, &["a"]).await;
        repo.enqueue("k", ReplicationOp::Copy, at(0)).await.unwrap();
        let task = only(&repo, "a", at(0)).await;
        let claimed = repo.claim(&task, at(60)).await.unwrap().unwrap();
        assert!(repo.retry(&claimed, at(10), "503").await.unwrap());
        assert!(repo.due("a", at(9), 10).await.unwrap().is_empty());
        let task = only(&repo, "a", at(10)).await;
        assert_eq!((task.attempts, task.queued_at), (1, at(0)));
        // A release counts no attempt.
        let claimed = repo.claim(&task, at(70)).await.unwrap().unwrap();
        repo.release(&claimed, at(11)).await.unwrap();
        assert_eq!(only(&repo, "a", at(11)).await.attempts, 1);
    }

    /// A delete queued while the copy runs waits for the copy's lease, so
    /// the copy cannot land after it, and the copy's end does not settle it.
    async fn a_delete_overtakes_the_copy_in_progress(pool: Pool) {
        let repo = repo(pool, &["a"]).await;
        repo.enqueue("k", ReplicationOp::Copy, at(0)).await.unwrap();
        let task = only(&repo, "a", at(0)).await;
        let copying = repo.claim(&task, at(60)).await.unwrap().unwrap();
        repo.enqueue("k", ReplicationOp::Delete, at(5))
            .await
            .unwrap();
        assert!(repo.due("a", at(59), 10).await.unwrap().is_empty());
        assert!(!repo.complete(&copying).await.unwrap());
        repo.release(&copying, at(6)).await.unwrap();
        let task = only(&repo, "a", at(6)).await;
        assert_eq!((task.op, task.queued_at), (ReplicationOp::Delete, at(5)));
        assert_eq!(repo.status("a").await.unwrap().deletes, 1);
    }

    async fn live_work_goes_ahead_of_backfill(pool: Pool) {
        let repo = repo(pool, &["a"]).await;
        repo.enqueue("queued", ReplicationOp::Delete, at(0))
            .await
            .unwrap();
        repo.enqueue_backfill("a", &names(&["old", "queued"]), at(0))
            .await
            .unwrap();
        repo.enqueue("new", ReplicationOp::Copy, at(9))
            .await
            .unwrap();
        let due = repo.due("a", at(10), 10).await.unwrap();
        let order: Vec<_> = due
            .iter()
            .map(|t| (t.storage_key.as_str(), t.op, t.backfill))
            .collect();
        assert_eq!(
            order,
            [
                ("queued", ReplicationOp::Delete, false),
                ("new", ReplicationOp::Copy, false),
                ("old", ReplicationOp::Copy, true),
            ]
        );
        assert_eq!(repo.due("a", at(10), 1).await.unwrap().len(), 1);
    }

    /// A backlog is as old as the oldest live operation; a backfill, which
    /// takes as long as it takes, is none.
    async fn backlogs_leave_the_backfill_out(pool: Pool) {
        let repo = repo(pool, &["a", "b", "c"]).await;
        assert!(repo.backlogs().await.unwrap().is_empty());
        for (key, second) in [("k", 5), ("l", 9)] {
            repo.enqueue(key, ReplicationOp::Copy, at(second))
                .await
                .unwrap();
        }
        for key in ["k", "l"] {
            let due = repo.due("c", at(10), 10).await.unwrap();
            let task = due.iter().find(|t| t.storage_key == key).unwrap();
            let claimed = repo.claim(task, at(60)).await.unwrap().unwrap();
            assert!(repo.complete(&claimed).await.unwrap());
        }
        for target in ["a", "c"] {
            repo.enqueue_backfill(target, &names(&["old"]), at(0))
                .await
                .unwrap();
        }
        let backlog = |target: &str| ReplicaBacklog {
            target: target.into(),
            oldest_queued_at: at(5),
        };
        assert_eq!(repo.backlogs().await.unwrap(), [backlog("a"), backlog("b")]);
    }

    async fn a_dropped_target_is_owed_nothing(pool: Pool) {
        let repo = repo(pool, &["a", "b"]).await;
        repo.enqueue("k", ReplicationOp::Copy, at(0)).await.unwrap();
        repo.set_targets(&names(&["b"]), at(1)).await.unwrap();
        repo.enqueue("l", ReplicationOp::Copy, at(1)).await.unwrap();
        assert_eq!(
            repo.status("a").await.unwrap(),
            ReplicationStatus::default()
        );
        assert_eq!(repo.status("b").await.unwrap().copies, 2);
    }

    /// `count` sealed chunks of one recording with an init segment, and one
    /// still open.
    async fn footage(pool: &Pool, count: u32) -> Vec<String> {
        let camera = Camera {
            id: CameraId::new(),
            name: "c".into(),
            url: "rtsp://".into(),
            transport: "tcp".into(),
            state: CameraState::Disabled,
            state_detail: None,
            created_at: at(0),
            updated_at: at(0),
        };
        SqlxCameraRepo::new(pool.clone())
            .create(&camera)
            .await
            .unwrap();
        let recordings = SqlxRecordingRepo::new(pool.clone());
        let recording: RecordingId = recordings.start(camera.id, at(0)).await.unwrap().id;
        recordings.set_init_key(recording, "init").await.unwrap();
        let chunks = SqlxChunkRepo::new(pool.clone());
        let mut keys = Vec::new();
        for n in 0..=count {
            let key = format!("chunk-{n}");
            chunks
                .open(&Chunk {
                    storage_key: key.clone(),
                    recording_id: recording,
                    camera_id: camera.id,
                    started_at: at(0),
                    ended_at: at(0),
                    size_bytes: 0,
                    state: ChunkState::Open,
                    motion: false,
                    tier: ChunkTier::Pending,
                })
                .await
                .unwrap();
            if n < count {
                chunks
                    .seal(&key, at(1), u64::from(n) + 1, false)
                    .await
                    .unwrap();
                keys.push(key);
            }
        }
        keys
    }

    /// The backfill is due once the target's store is open, covers every
    /// sealed chunk, and comes due again only when the store is replaced.
    async fn a_backfill_covers_each_store_once(pool: Pool) {
        let keys = footage(&pool, 3).await;
        let repo = repo(pool.clone(), &["a"]).await;
        let stills = SqlxStillRepo::new(pool.clone());
        let stores = SqlxStoreIdentityRepo::new(pool);
        assert_eq!(repo.backfill_due("a").await.unwrap(), None);
        let claim = Uuid::now_v7();
        let open = |sequence| StoreOpenRow {
            sequence,
            id: Uuid::now_v7(),
        };
        let first = stores.insert_or_get("a", Uuid::now_v7()).await.unwrap().id;
        assert_eq!(repo.backfill_due("a").await.unwrap(), None, "never opened");
        assert!(stores.claim(first, claim, at(0)).await.unwrap());
        assert!(stores.complete_open(first, claim, open(1)).await.unwrap());
        assert_eq!(repo.backfill_due("a").await.unwrap(), Some(first));

        repo.enqueue(&keys[1], ReplicationOp::Delete, at(0))
            .await
            .unwrap();
        let page = repo.backfill_media("a", "", 2, at(1)).await.unwrap();
        assert_eq!(page.as_deref(), Some(keys[1].as_str()));
        let page = repo.backfill_media("a", &keys[1], 2, at(1)).await.unwrap();
        assert_eq!(page.as_deref(), Some(keys[2].as_str()));
        let page = repo.backfill_media("a", &keys[2], 2, at(1)).await.unwrap();
        assert_eq!(page, None);
        let status = repo.status("a").await.unwrap();
        assert_eq!((status.copies, status.deletes), (2, 1));

        // Stills page with the chunks, in one key order.
        let old = still(&stills, "chunk-1b").await;
        let last = still(&stills, "still-9").await;
        let page = repo.backfill_media("a", &keys[1], 1, at(1)).await.unwrap();
        assert_eq!(page.as_deref(), Some(old.as_str()));
        let page = repo.backfill_media("a", &old, 9, at(1)).await.unwrap();
        assert_eq!(page.as_deref(), Some(last.as_str()));
        assert_eq!(repo.status("a").await.unwrap().copies, 4);

        repo.finish_backfill("a", first).await.unwrap();
        assert_eq!(repo.backfill_due("a").await.unwrap(), None);

        let second = Uuid::now_v7();
        stores.replace("a", second, claim).await.unwrap();
        assert!(stores.complete_open(second, claim, open(1)).await.unwrap());
        assert_eq!(repo.backfill_due("a").await.unwrap(), Some(second));
    }

    /// A still frame stored under `key`.
    async fn still(stills: &SqlxStillRepo, key: &str) -> String {
        let row = StillRow {
            id: StillId::new(),
            camera_id: CameraId::new(),
            kind: StillKind::Snapshot,
            review_item_id: None,
            label: None,
            started_at: at(0),
            ended_at: at(0),
            width: 1,
            height: 1,
            tiles: None,
            storage_key: key.into(),
            size_bytes: 7,
        };
        stills.insert(&row).await.unwrap();
        row.storage_key
    }

    async fn stored_objects_are_listed_in_pages(pool: Pool) {
        let repo = repo(pool.clone(), &[]).await;
        assert_eq!(repo.last_chunk_started_at().await.unwrap(), None);
        let keys = footage(&pool, 3).await;
        assert_eq!(repo.last_chunk_started_at().await.unwrap(), Some(at(0)));
        let first = repo.sealed_chunks("", 2).await.unwrap();
        assert_eq!(first, [(keys[0].clone(), 1), (keys[1].clone(), 2)]);
        let rest = repo.sealed_chunks(&keys[1], 2).await.unwrap();
        assert_eq!(rest, [(keys[2].clone(), 3)]);
        assert_eq!(repo.init_segments().await.unwrap(), ["init"]);

        let stills = SqlxStillRepo::new(pool);
        for key in ["s1", "s2", "s3"] {
            still(&stills, key).await;
        }
        assert_eq!(repo.stills("", 2).await.unwrap(), ["s1", "s2"]);
        assert_eq!(repo.stills("s2", 2).await.unwrap(), ["s3"]);
    }
}
