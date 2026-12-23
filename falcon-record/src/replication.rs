//! Off-site replication (adr/0063): what the redundant storage stored or
//! deleted is recorded in the database's outbox ([`DbOutbox`]), and one
//! [`Replicator`] per target works its queue off, so a target that was down,
//! or a restart, delays a copy instead of losing it.
//!
//! Objects are copied as the primary stores them, sealed when footage
//! encryption is on, so a target never holds more than the primary does.
//! Design: [storage/redundancy](../../docs/storage/redundancy.md).

use std::hash::{BuildHasher as _, Hasher as _};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use falcon_core::{Backoff, Clock, HealthSignal, jittered};
use falcon_db::{DbError, ReplicationOp, ReplicationRepo, ReplicationTask};
use falcon_storage::{
    ContentType, ReplicaOutbox, SNAPSHOT_PREFIX, Storage, StorageError, StorageKey, StoreIdentities,
};
use jiff::{SignedDuration, Timestamp};
use metrics::{counter, gauge};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, instrument, warn};

use crate::error::RecordError;

/// How often a caught-up target's queue is looked at, and so about how far
/// it trails the primary.
const POLL: Duration = Duration::from_secs(5);
/// The longest wait between passes at a target that keeps failing.
const POLL_MAX: Duration = Duration::from_secs(60);
/// Tasks read per query.
const BATCH: u32 = 32;
/// Chunks queued per backfill statement, so none holds the database's one
/// writer for long.
const BACKFILL_PAGE: u32 = 5_000;
/// Database snapshots listed per request.
const LIST_PAGE: usize = 1000;
/// The longest one attempt may take.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(600);
/// How long a claim keeps others off a task. Longer than an attempt, so
/// only a worker that died loses one.
const LEASE: SignedDuration = SignedDuration::from_mins(15);
/// The wait after a task's first failed attempt, doubled by each further
/// one up to [`RETRY_MAX`].
const RETRY_FIRST: Duration = Duration::from_secs(10);
const RETRY_MAX: Duration = Duration::from_secs(600);
/// Failed passes in a row before a target degrades health.
const DEGRADE_AFTER: u32 = 3;
/// The shortest time between counts of what a target is owed.
const SAMPLE_EVERY: SignedDuration = SignedDuration::from_secs(15);

/// The database's outbox as the [`ReplicaOutbox`] the storage stack writes.
#[derive(Clone)]
pub struct DbOutbox(Arc<dyn ReplicationRepo>);

impl DbOutbox {
    #[must_use]
    pub fn new(repo: Arc<dyn ReplicationRepo>) -> Self {
        Self(repo)
    }

    async fn enqueue(&self, key: &StorageKey, op: ReplicationOp) -> Result<(), StorageError> {
        self.0
            .enqueue(key.as_str(), op, Timestamp::now())
            .await
            .map_err(|e| StorageError::Outbox(e.to_string()))
    }
}

impl std::fmt::Debug for DbOutbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbOutbox").finish_non_exhaustive()
    }
}

#[async_trait]
impl ReplicaOutbox for DbOutbox {
    async fn copy(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.enqueue(key, ReplicationOp::Copy).await
    }

    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        self.enqueue(key, ReplicationOp::Delete).await
    }
}

/// An off-site store and the location its queue is kept under.
#[derive(Clone)]
pub struct ReplicaTarget {
    /// The store's location (adr/0061).
    pub location: String,
    pub storage: Arc<dyn Storage>,
}

impl std::fmt::Debug for ReplicaTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplicaTarget")
            .field("location", &self.location)
            .finish_non_exhaustive()
    }
}

/// How one attempt at a task ended.
enum Attempt {
    Done,
    /// The target already held the object.
    Held,
    /// The object is gone from every store it is read from.
    SourceMissing,
    /// It could not be read: another object may still copy.
    SourceFailed(String),
    /// The target did not take it, and will likely not take the next.
    TargetFailed(String),
}

/// How a pass over a target's queue ended.
#[derive(Debug, PartialEq, Eq)]
enum Pass {
    /// The target was sent nothing, or nothing that could be read, which
    /// says nothing about it.
    Idle,
    /// The target took, or already held, something.
    CaughtUp,
    TargetFailed(String),
}

/// Works off what one target is owed.
pub struct Replicator {
    target: ReplicaTarget,
    /// What copies are read from: the primary, then its fallbacks.
    source: Arc<dyn Storage>,
    identities: StoreIdentities,
    repo: Arc<dyn ReplicationRepo>,
    health: Arc<HealthSignal>,
    clock: Arc<dyn Clock>,
    sampled: Mutex<Option<Timestamp>>,
}

impl std::fmt::Debug for Replicator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Replicator")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

impl Replicator {
    /// `source` is the raw storage stack, below encryption, and `identities`
    /// the stores behind it. `health` is shared by every target, each a
    /// cause of its own.
    #[must_use]
    pub fn new(
        target: ReplicaTarget,
        source: Arc<dyn Storage>,
        identities: StoreIdentities,
        repo: Arc<dyn ReplicationRepo>,
        health: Arc<HealthSignal>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            target,
            source,
            identities,
            repo,
            health,
            clock,
            sampled: Mutex::new(None),
        }
    }

    /// Work the queue off until `cancel` fires. A failing target is tried
    /// again at growing intervals, and degrades health until it takes
    /// something.
    #[instrument(skip_all, fields(target = %self.target.location))]
    pub async fn run(&self, cancel: CancellationToken) -> Result<(), RecordError> {
        info!("replicator started");
        let mut backoff = Backoff::new(POLL, POLL_MAX, 2.0);
        let mut failed_passes = 0;
        loop {
            let failure = match self.pass(&cancel).await {
                Ok(Pass::Idle) => None,
                Ok(Pass::CaughtUp) => {
                    failed_passes = 0;
                    backoff.reset();
                    self.health.recover_cause(
                        &self.target.location,
                        format!("replication to {} works again", self.target.location),
                    );
                    None
                }
                Ok(Pass::TargetFailed(e)) => Some(e),
                Err(e) => Some(e.to_string()),
            };
            let wait = match failure {
                None => POLL,
                Some(e) => {
                    failed_passes += 1;
                    warn!(error = %e, failed_passes, "replication pass failed; will retry");
                    if failed_passes >= DEGRADE_AFTER {
                        self.health.degrade_cause(
                            &self.target.location,
                            format!("replication to {} is failing: {e}", self.target.location),
                        );
                    }
                    backoff.next_delay()
                }
            };
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                () = self.clock.sleep(wait) => {}
            }
        }
    }

    /// Queue the backfill the target needs, then attempt what is due until
    /// nothing is, the target fails or `cancel` fires.
    async fn pass(&self, cancel: &CancellationToken) -> Result<Pass, RecordError> {
        self.sample().await?;
        self.backfill().await?;
        let mut outcome = Pass::Idle;
        loop {
            let due = self
                .repo
                .due(&self.target.location, self.clock.now(), BATCH)
                .await?;
            if due.is_empty() {
                return Ok(outcome);
            }
            for task in due {
                self.sample().await?;
                let Some(claimed) = self.repo.claim(&task, self.clock.now() + LEASE).await? else {
                    continue;
                };
                let attempt = tokio::select! {
                    () = cancel.cancelled() => {
                        self.repo.release(&claimed, self.clock.now()).await?;
                        return Ok(outcome);
                    }
                    attempt = tokio::time::timeout(ATTEMPT_TIMEOUT, self.attempt(&claimed)) => {
                        attempt.unwrap_or_else(|_| {
                            Attempt::TargetFailed(format!("no result within {ATTEMPT_TIMEOUT:?}"))
                        })
                    }
                };
                let took = matches!(attempt, Attempt::Done | Attempt::Held);
                if let Some(error) = self.settle(&claimed, attempt).await? {
                    return Ok(Pass::TargetFailed(error));
                }
                if took {
                    outcome = Pass::CaughtUp;
                }
            }
        }
    }

    /// Queue everything stored before the target's store was one, once per
    /// store: a disk swapped behind the same location starts empty too.
    async fn backfill(&self) -> Result<(), RecordError> {
        let location = &self.target.location;
        let Some(store) = self.repo.backfill_due(location).await? else {
            return Ok(());
        };
        info!(%store, "backfilling a new replication target");
        let mut after = String::new();
        while let Some(last) = self
            .repo
            .backfill_chunks(location, &after, BACKFILL_PAGE, self.clock.now())
            .await?
        {
            after = last;
        }
        let mut rest = self.repo.init_segments().await?;
        let mut after = None;
        loop {
            let page = self
                .source
                .list(SNAPSHOT_PREFIX.to_string(), after, LIST_PAGE)
                .await?;
            let Some(last) = page.last() else { break };
            after = Some(last.key.as_str().to_string());
            rest.extend(page.into_iter().map(|object| object.key.into_string()));
        }
        self.repo
            .enqueue_backfill(location, &rest, self.clock.now())
            .await?;
        self.repo.finish_backfill(location, store).await?;
        Ok(())
    }

    async fn attempt(&self, task: &ReplicationTask) -> Attempt {
        let key = match StorageKey::new(&task.storage_key) {
            Ok(key) => key,
            // Only a key that was stored under is ever queued.
            Err(e) => return Attempt::SourceFailed(e.to_string()),
        };
        match task.op {
            ReplicationOp::Copy => self.copy(&key, task.backfill).await,
            ReplicationOp::Delete => match self.target.storage.delete(&key).await {
                Ok(()) => Attempt::Done,
                Err(e) => Attempt::TargetFailed(e.to_string()),
            },
        }
    }

    async fn copy(&self, key: &StorageKey, backfill: bool) -> Attempt {
        // A replaced location's old disk may come back, and an interrupted
        // backfill is queued again: do not send what is already there.
        if backfill {
            match self.already_held(key).await {
                Ok(true) => return Attempt::Held,
                Ok(false) => {}
                Err(attempt) => return attempt,
            }
        }
        let body = match self.source.get(key).await {
            Ok(body) => body,
            Err(StorageError::NotFound { .. }) => return self.missing(key).await,
            Err(e) => return Attempt::SourceFailed(e.to_string()),
        };
        match self
            .target
            .storage
            .put(key, body, ContentType::octet_stream())
            .await
        {
            Ok(()) => Attempt::Done,
            Err(e) => Attempt::TargetFailed(e.to_string()),
        }
    }

    async fn already_held(&self, key: &StorageKey) -> Result<bool, Attempt> {
        let source = self
            .source
            .head(key)
            .await
            .map_err(|e| Attempt::SourceFailed(e.to_string()))?;
        let held = self
            .target
            .storage
            .head(key)
            .await
            .map_err(|e| Attempt::TargetFailed(e.to_string()))?;
        Ok(matches!((source, held), (Some(a), Some(b)) if a.size == b.size))
    }

    /// Whether an object no store returned is really gone. A read passes
    /// over a store that errors, so `NotFound` alone is no proof: every
    /// store must be this database's and answer that it lacks the object.
    async fn missing(&self, key: &StorageKey) -> Attempt {
        if let Err(e) = self.identities.verify_for_recovery().await {
            return Attempt::SourceFailed(e.to_string());
        }
        match self.source.head(key).await {
            Ok(None) => Attempt::SourceMissing,
            Ok(Some(_)) => Attempt::SourceFailed("the object could not be read".to_string()),
            Err(e) => Attempt::SourceFailed(e.to_string()),
        }
    }

    /// Record how an attempt ended. Returns the error when the target is
    /// what failed. A newer operation that replaced the task meanwhile is
    /// made due now, since the attempt it waited for is over.
    async fn settle(
        &self,
        claimed: &ReplicationTask,
        attempt: Attempt,
    ) -> Result<Option<String>, DbError> {
        let (result, retry, target_error) = match attempt {
            Attempt::Done => ("ok", None, None),
            Attempt::Held => ("held", None, None),
            Attempt::SourceMissing => {
                error!(
                    key = %claimed.storage_key,
                    "an object owed to a replica is in no store; it cannot be copied"
                );
                ("source_missing", None, None)
            }
            Attempt::SourceFailed(e) => {
                warn!(key = %claimed.storage_key, error = %e, "replication source read failed");
                ("source_err", Some(e), None)
            }
            Attempt::TargetFailed(e) => ("err", Some(e.clone()), Some(e)),
        };
        counter!(
            "falcon_replication_total",
            "target" => self.target.location.clone(),
            "op" => claimed.op.as_str(),
            "result" => result,
        )
        .increment(1);
        let now = self.clock.now();
        let current = match retry {
            None => self.repo.complete(claimed).await?,
            Some(error) => {
                let wait = retry_delay(claimed.attempts, entropy());
                self.repo.retry(claimed, now + wait, &error).await?
            }
        };
        if !current {
            self.repo.release(claimed, now).await?;
        }
        Ok(target_error)
    }

    /// Publish how far behind the target is, at most every [`SAMPLE_EVERY`]:
    /// counting a long backfill is not free.
    async fn sample(&self) -> Result<(), DbError> {
        let now = self.clock.now();
        {
            let mut sampled = self.sampled.lock();
            if sampled.is_some_and(|at| now.duration_since(at) < SAMPLE_EVERY) {
                return Ok(());
            }
            *sampled = Some(now);
        }
        let status = self.repo.status(&self.target.location).await?;
        let lag = status
            .oldest_queued_at
            .map_or(0.0, |at| now.duration_since(at).as_secs_f64().max(0.0));
        for (op, owed) in [
            (ReplicationOp::Copy, status.copies),
            (ReplicationOp::Delete, status.deletes),
        ] {
            gauge!(
                "falcon_replication_pending",
                "target" => self.target.location.clone(),
                "op" => op.as_str(),
            )
            .set(owed as f64);
        }
        gauge!("falcon_replication_lag_seconds", "target" => self.target.location.clone()).set(lag);
        Ok(())
    }
}

/// The wait before the attempt after `failed` earlier failures and one more.
fn retry_delay(failed: u32, entropy: u64) -> Duration {
    let base = RETRY_FIRST
        .saturating_mul(2_u32.saturating_pow(failed))
        .min(RETRY_MAX);
    jittered(base, entropy)
}

/// A number no two processes are likely to share, from the hasher's keys.
fn entropy() -> u64 {
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

#[cfg(test)]
mod tests;
