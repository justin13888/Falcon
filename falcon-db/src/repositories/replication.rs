//! The replication outbox (adr/0063): what each off-site target is still
//! owed. A task stays until its target has the copy, or no longer has the
//! object, so an outage or a restart loses nothing.

mod rows;
mod store;

use async_trait::async_trait;
use falcon_core::ReplicaBacklog;
use jiff::Timestamp;
use uuid::Uuid;

use crate::error::DbError;

pub use store::SqlxReplicationRepo;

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
    /// What `target` is still owed for `key`, if anything.
    async fn owed(&self, target: &str, key: &str) -> Result<Option<ReplicationOp>, DbError>;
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
