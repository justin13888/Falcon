//! One task's attempt at a replica, and how it is settled.

use std::hash::{BuildHasher as _, Hasher as _};
use std::time::Duration;

use falcon_core::jittered;
use falcon_db::{DbError, ReplicationOp, ReplicationTask};
use falcon_storage::{ContentType, StorageError, StorageKey};
use metrics::counter;
use tracing::{error, warn};

use super::{RETRY_FIRST, RETRY_MAX, Replicator};

/// How one attempt at a task ended.
pub(super) enum Attempt {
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

impl Replicator {
    pub(super) async fn attempt(&self, task: &ReplicationTask) -> Attempt {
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
    pub(super) async fn settle(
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
}

/// The wait before the attempt after `failed` earlier failures and one more.
pub(super) fn retry_delay(failed: u32, entropy: u64) -> Duration {
    let base = RETRY_FIRST
        .saturating_mul(2_u32.saturating_pow(failed))
        .min(RETRY_MAX);
    jittered(base, entropy)
}

/// A number no two processes are likely to share, from the hasher's keys.
pub(super) fn entropy() -> u64 {
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}
