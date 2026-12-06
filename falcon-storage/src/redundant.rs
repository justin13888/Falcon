//! Redundant storage that fans a write out to multiple backends with a
//! budget for the primary→fallback chain and best-effort async replicas.
//!
//! Configuration mirrors `falcon-core::StorageConfig`:
//! - `primary`: the canonical destination. A write succeeds iff this (or a
//!   fallback within the wall-clock budget) succeeds.
//! - `fallbacks`: synchronous fallbacks tried in order. Each consumes some
//!   of the budget; we never start one once the budget is exhausted.
//! - `replicas`: best-effort asynchronous copies. Spawned via Tokio; failures
//!   are logged + counted but never propagated.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use metrics::{counter, histogram};
use tracing::{debug, instrument, warn};

use crate::error::StorageError;
use crate::storage::{ContentType, ObjectMetadata, Storage, StorageKey};

#[derive(Clone)]
pub struct RedundantStorage {
    inner: Arc<Inner>,
}

struct Inner {
    primary: Arc<dyn Storage>,
    fallbacks: Vec<Arc<dyn Storage>>,
    replicas: Vec<Arc<dyn Storage>>,
    budget: Duration,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("primary", &self.primary.name())
            .field(
                "fallbacks",
                &self.fallbacks.iter().map(|s| s.name()).collect::<Vec<_>>(),
            )
            .field(
                "replicas",
                &self.replicas.iter().map(|s| s.name()).collect::<Vec<_>>(),
            )
            .field("budget", &self.budget)
            .finish()
    }
}

impl std::fmt::Debug for RedundantStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedundantStorage")
            .field("inner", &self.inner)
            .finish()
    }
}

impl RedundantStorage {
    /// Compose backends. `budget` is the wall-clock window during which the
    /// primary + fallbacks must succeed; once it elapses, further fallbacks
    /// are skipped and the write is reported as failed.
    pub fn new(
        primary: Arc<dyn Storage>,
        fallbacks: Vec<Arc<dyn Storage>>,
        replicas: Vec<Arc<dyn Storage>>,
        budget: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                primary,
                fallbacks,
                replicas,
                budget,
            }),
        }
    }
}

#[async_trait]
impl Storage for RedundantStorage {
    fn name(&self) -> &str {
        "redundant"
    }

    // `last_err` is updated on each failure; only the final iteration's
    // value is actually read in the AllBackendsFailed message, but the
    // intermediate writes still document intent on each failed attempt.
    #[allow(unused_assignments)]
    #[instrument(skip(self, body), fields(key = %key))]
    async fn put(
        &self,
        key: &StorageKey,
        body: Bytes,
        content_type: ContentType,
    ) -> Result<(), StorageError> {
        let started = Instant::now();
        let mut tried = Vec::<String>::new();
        let mut last_err: Option<StorageError> = None;
        let primary_name = self.inner.primary.name().to_string();
        let put_result = try_put(
            self.inner.primary.as_ref(),
            key,
            body.clone(),
            content_type.clone(),
            self.inner.budget,
            started,
        )
        .await;
        match put_result {
            Ok(()) => {
                counter!("falcon_storage_put_total", "backend" => primary_name.clone(), "result" => "ok")
                    .increment(1);
                histogram!("falcon_storage_put_seconds", "backend" => primary_name.clone())
                    .record(started.elapsed().as_secs_f64());
                self.spawn_replicas(key.clone(), body, content_type);
                return Ok(());
            }
            // Time ran out (pre-check or timeout): the chain stops here with
            // the budget error — untried fallbacks stay untried
            // (docs/storage/redundancy.md, disjoint terminal errors).
            Err(AttemptError::Exhausted(e)) => {
                counter!("falcon_storage_put_total", "backend" => primary_name.clone(), "result" => "err")
                    .increment(1);
                return Err(e);
            }
            Err(AttemptError::Failed(e)) => {
                counter!("falcon_storage_put_total", "backend" => primary_name.clone(), "result" => "err")
                    .increment(1);
                tried.push(primary_name);
                last_err = Some(e);
            }
        }

        for fallback in &self.inner.fallbacks {
            if started.elapsed() >= self.inner.budget {
                return Err(StorageError::BudgetExhausted {
                    key: key.as_str().to_string(),
                    budget: self.inner.budget,
                    elapsed: started.elapsed(),
                });
            }
            let backend_name = fallback.name().to_string();
            // Measure only this backend's attempt latency, not elapsed-since-put-start.
            let attempt_started = Instant::now();
            match try_put(
                fallback.as_ref(),
                key,
                body.clone(),
                content_type.clone(),
                self.inner.budget,
                started,
            )
            .await
            {
                Ok(()) => {
                    counter!("falcon_storage_put_total", "backend" => backend_name.clone(), "result" => "fallback_ok")
                        .increment(1);
                    histogram!("falcon_storage_put_seconds", "backend" => backend_name.clone())
                        .record(attempt_started.elapsed().as_secs_f64());
                    warn!(
                        backend = %backend_name,
                        tried = ?tried,
                        key = %key,
                        "primary failed; succeeded on fallback"
                    );
                    self.spawn_replicas(key.clone(), body, content_type);
                    return Ok(());
                }
                Err(AttemptError::Exhausted(e)) => {
                    counter!("falcon_storage_put_total", "backend" => backend_name.clone(), "result" => "err")
                        .increment(1);
                    return Err(e);
                }
                Err(AttemptError::Failed(e)) => {
                    counter!("falcon_storage_put_total", "backend" => backend_name.clone(), "result" => "err")
                        .increment(1);
                    tried.push(backend_name);
                    last_err = Some(e);
                }
            }
        }

        Err(StorageError::AllBackendsFailed {
            key: key.as_str().to_string(),
            tried,
            last: last_err.map_or_else(|| "unknown".to_string(), |e| e.to_string()),
        })
    }

    #[instrument(skip(self), fields(key = %key))]
    async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
        match self.inner.primary.get(key).await {
            Ok(b) => return Ok(b),
            Err(StorageError::NotFound { .. }) => {}
            Err(e) => {
                warn!(error = %e, key = %key, "primary get failed; trying fallbacks");
            }
        }
        for fallback in &self.inner.fallbacks {
            match fallback.get(key).await {
                Ok(b) => return Ok(b),
                Err(StorageError::NotFound { .. }) => continue,
                Err(e) => {
                    warn!(error = %e, backend = %fallback.name(), key = %key, "fallback get failed");
                }
            }
        }
        Err(StorageError::NotFound {
            key: key.as_str().to_string(),
        })
    }

    /// Same read order as [`get`](Storage::get): the primary, then each
    /// fallback that may hold the object a failed primary write left there.
    #[instrument(skip(self), fields(key = %key, offset, len))]
    async fn get_range(
        &self,
        key: &StorageKey,
        offset: u64,
        len: u64,
    ) -> Result<Bytes, StorageError> {
        match self.inner.primary.get_range(key, offset, len).await {
            Ok(b) => return Ok(b),
            Err(StorageError::NotFound { .. }) => {}
            Err(e) => {
                warn!(error = %e, key = %key, "primary ranged get failed; trying fallbacks");
            }
        }
        for fallback in &self.inner.fallbacks {
            match fallback.get_range(key, offset, len).await {
                Ok(b) => return Ok(b),
                Err(StorageError::NotFound { .. }) => continue,
                Err(e) => {
                    warn!(error = %e, backend = %fallback.name(), key = %key,
                        "fallback ranged get failed");
                }
            }
        }
        Err(StorageError::NotFound {
            key: key.as_str().to_string(),
        })
    }

    #[instrument(skip(self), fields(key = %key))]
    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        // Delete from primary AND all fallbacks/replicas to avoid resurrection.
        // We report failure only if the primary delete fails.
        let mut err = None;
        if let Err(e) = self.inner.primary.delete(key).await {
            err = Some(e);
        }
        for s in self
            .inner
            .fallbacks
            .iter()
            .chain(self.inner.replicas.iter())
        {
            if let Err(e) = s.delete(key).await {
                debug!(error = %e, backend = %s.name(), "secondary delete failed (continuing)");
            }
        }
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
        if let Some(m) = self.inner.primary.head(key).await? {
            return Ok(Some(m));
        }
        for fallback in &self.inner.fallbacks {
            if let Some(m) = fallback.head(key).await? {
                return Ok(Some(m));
            }
        }
        Ok(None)
    }

    async fn list(
        &self,
        prefix: String,
        after: Option<String>,
        limit: usize,
    ) -> Result<Vec<ObjectMetadata>, StorageError> {
        self.inner.primary.list(prefix, after, limit).await
    }
}

/// Outcome of one failed backend attempt. The distinction drives the two
/// disjoint terminal errors pinned in docs/storage/redundancy.md: an
/// `Exhausted` attempt means the wall-clock budget ran out and the chain must
/// stop with `BudgetExhausted`; a `Failed` attempt means the backend itself
/// failed within budget and the chain may continue toward
/// `AllBackendsFailed`.
enum AttemptError {
    /// Budget pre-check hit zero, or the attempt timed out. Terminal.
    Exhausted(StorageError),
    /// The backend's own `put` failed within budget.
    Failed(StorageError),
}

async fn try_put(
    storage: &dyn Storage,
    key: &StorageKey,
    body: Bytes,
    content_type: ContentType,
    budget: Duration,
    started: Instant,
) -> Result<(), AttemptError> {
    let remaining = budget.checked_sub(started.elapsed()).unwrap_or_default();
    if remaining.is_zero() {
        return Err(AttemptError::Exhausted(StorageError::BudgetExhausted {
            key: key.as_str().to_string(),
            budget,
            elapsed: started.elapsed(),
        }));
    }
    match tokio::time::timeout(remaining, storage.put(key, body, content_type)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(AttemptError::Failed(e)),
        Err(_) => Err(AttemptError::Exhausted(StorageError::BudgetExhausted {
            key: key.as_str().to_string(),
            budget,
            elapsed: started.elapsed(),
        })),
    }
}

impl RedundantStorage {
    fn spawn_replicas(&self, key: StorageKey, body: Bytes, content_type: ContentType) {
        if self.inner.replicas.is_empty() {
            return;
        }
        let replicas = self.inner.replicas.clone();
        tokio::spawn(async move {
            // One task per replica so a slow replica does not delay the others;
            // wall-clock is the max of replica latencies, not the sum.
            let mut set = tokio::task::JoinSet::new();
            for replica in replicas {
                let key = key.clone();
                let body = body.clone();
                let content_type = content_type.clone();
                set.spawn(async move {
                    let backend_name = replica.name().to_string();
                    let started = Instant::now();
                    match replica.put(&key, body, content_type).await {
                        Ok(()) => {
                            counter!("falcon_storage_put_total", "backend" => backend_name.clone(), "result" => "replica_ok")
                                .increment(1);
                            histogram!("falcon_storage_put_seconds", "backend" => backend_name.clone())
                                .record(started.elapsed().as_secs_f64());
                        }
                        Err(e) => {
                            counter!("falcon_storage_put_total", "backend" => backend_name.clone(), "result" => "replica_err")
                                .increment(1);
                            warn!(error = %e, backend = %backend_name, key = %key, "replica write failed");
                        }
                    }
                });
            }
            set.join_all().await;
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use async_trait::async_trait;
    use bytes::Bytes;

    use super::*;
    use crate::OpendalStorage;
    use crate::storage::{ContentType, ObjectMetadata, Storage, StorageKey};

    /// A test backend that fails the first N `put`s and succeeds after.
    struct FlakyBackend {
        name: &'static str,
        attempts: AtomicU32,
        fail_until: u32,
    }
    impl FlakyBackend {
        fn new(name: &'static str, fail_until: u32) -> Self {
            Self {
                name,
                attempts: AtomicU32::new(0),
                fail_until,
            }
        }
    }
    #[async_trait]
    impl Storage for FlakyBackend {
        fn name(&self) -> &str {
            self.name
        }
        async fn put(
            &self,
            _key: &StorageKey,
            _body: Bytes,
            _content_type: ContentType,
        ) -> Result<(), StorageError> {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.fail_until {
                return Err(StorageError::Backend {
                    backend: self.name.to_string(),
                    source: crate::error::BackendError::KeyVault("simulated".into()),
                });
            }
            Ok(())
        }
        async fn get(&self, _key: &StorageKey) -> Result<Bytes, StorageError> {
            unimplemented!()
        }
        async fn delete(&self, _key: &StorageKey) -> Result<(), StorageError> {
            Ok(())
        }
        async fn head(&self, _key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
            Ok(None)
        }
        async fn list(
            &self,
            _prefix: String,
            _after: Option<String>,
            _limit: usize,
        ) -> Result<Vec<ObjectMetadata>, StorageError> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn primary_success_no_fallback_invoked() {
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let fallback: Arc<dyn Storage> = Arc::new(FlakyBackend::new("fb", 10));
        let r = RedundantStorage::new(
            primary.clone(),
            vec![fallback.clone()],
            vec![],
            Duration::from_secs(5),
        );
        let key = StorageKey::new("a.bin").unwrap();
        r.put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap();
        assert!(primary.head(&key).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn primary_fails_falls_back() {
        let primary: Arc<dyn Storage> = Arc::new(FlakyBackend::new("p", 100));
        let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let r = RedundantStorage::new(
            primary,
            vec![fallback.clone()],
            vec![],
            Duration::from_secs(5),
        );
        let key = StorageKey::new("a.bin").unwrap();
        r.put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap();
        assert!(fallback.head(&key).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn all_backends_fail_returns_all_backends_failed() {
        let primary: Arc<dyn Storage> = Arc::new(FlakyBackend::new("p", 100));
        let fallback: Arc<dyn Storage> = Arc::new(FlakyBackend::new("fb", 100));
        let r = RedundantStorage::new(primary, vec![fallback], vec![], Duration::from_secs(5));
        let key = StorageKey::new("a.bin").unwrap();
        let err = r
            .put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap_err();
        assert!(
            matches!(err, StorageError::AllBackendsFailed { .. }),
            "got {err:?}"
        );
    }

    /// docs/storage/redundancy.md pins the two terminal errors as disjoint:
    /// `BudgetExhausted` = time ran out. With zero fallbacks, a primary that
    /// times out must therefore surface `BudgetExhausted`, not
    /// `AllBackendsFailed`.
    #[tokio::test(start_paused = true)]
    async fn primary_timeout_with_no_fallbacks_is_budget_exhausted() {
        let primary: Arc<dyn Storage> =
            Arc::new(SlowBackend::new("slow-p", Duration::from_secs(60)));
        let r = RedundantStorage::new(primary, vec![], vec![], Duration::from_millis(100));
        let key = StorageKey::new("a.bin").unwrap();
        let err = r
            .put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap_err();
        assert!(
            matches!(err, StorageError::BudgetExhausted { .. }),
            "got {err:?}"
        );
    }

    /// Same contract when the FINAL backend in the chain is the one that
    /// times out: time ran out, so the error is `BudgetExhausted`.
    #[tokio::test(start_paused = true)]
    async fn final_fallback_timeout_is_budget_exhausted() {
        let primary: Arc<dyn Storage> = Arc::new(FlakyBackend::new("p", 100));
        let fallback: Arc<dyn Storage> =
            Arc::new(SlowBackend::new("slow-fb", Duration::from_secs(60)));
        let r = RedundantStorage::new(primary, vec![fallback], vec![], Duration::from_millis(100));
        let key = StorageKey::new("a.bin").unwrap();
        let err = r
            .put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap_err();
        assert!(
            matches!(err, StorageError::BudgetExhausted { .. }),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn replicas_fire_after_primary_success() {
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let replica: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let r = RedundantStorage::new(
            primary,
            vec![],
            vec![replica.clone()],
            Duration::from_secs(5),
        );
        let key = StorageKey::new("a.bin").unwrap();
        r.put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap();
        // The replica write runs on a spawned task. Yield until it lands.
        for _ in 0..50 {
            if replica.head(&key).await.unwrap().is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("replica never received the write");
    }

    /// A test backend that sleeps `delay` before delegating to an in-memory
    /// store — used to prove replica fan-out is concurrent, not sequential.
    struct SlowBackend {
        name: &'static str,
        delay: Duration,
        inner: OpendalStorage,
    }
    impl SlowBackend {
        fn new(name: &'static str, delay: Duration) -> Self {
            Self {
                name,
                delay,
                inner: OpendalStorage::memory().unwrap(),
            }
        }
    }
    #[async_trait]
    impl Storage for SlowBackend {
        fn name(&self) -> &str {
            self.name
        }
        async fn put(
            &self,
            key: &StorageKey,
            body: Bytes,
            content_type: ContentType,
        ) -> Result<(), StorageError> {
            tokio::time::sleep(self.delay).await;
            self.inner.put(key, body, content_type).await
        }
        async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
            self.inner.get(key).await
        }
        async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
            self.inner.delete(key).await
        }
        async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
            self.inner.head(key).await
        }
        async fn list(
            &self,
            prefix: String,
            after: Option<String>,
            limit: usize,
        ) -> Result<Vec<ObjectMetadata>, StorageError> {
            self.inner.list(prefix, after, limit).await
        }
    }

    #[tokio::test]
    async fn replicas_fan_out_concurrently() {
        // Two replicas, each of which takes ~200ms to write. If the fan-out is
        // concurrent, wall-clock until both land is ~max (≈200ms); if it were
        // sequential it would be ~sum (≈400ms).
        let replica_delay = Duration::from_millis(200);
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let replica_a: Arc<dyn Storage> = Arc::new(SlowBackend::new("ra", replica_delay));
        let replica_b: Arc<dyn Storage> = Arc::new(SlowBackend::new("rb", replica_delay));
        let r = RedundantStorage::new(
            primary,
            vec![],
            vec![replica_a.clone(), replica_b.clone()],
            Duration::from_secs(5),
        );
        let key = StorageKey::new("a.bin").unwrap();

        let start = Instant::now();
        r.put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap();
        // Wait until both replicas have received the write.
        loop {
            let a = replica_a.head(&key).await.unwrap().is_some();
            let b = replica_b.head(&key).await.unwrap().is_some();
            if a && b {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "replicas never both landed"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let elapsed = start.elapsed();
        // Concurrent fan-out finishes near the max (~200ms). Sequential would be
        // ~400ms. A 350ms ceiling separates the two while tolerating scheduling
        // jitter and the 5ms poll granularity.
        assert!(
            elapsed < Duration::from_millis(350),
            "replica fan-out took {elapsed:?}; expected ~max (200ms) not ~sum (400ms) — looks sequential"
        );
    }

    /// A test backend delegating to memory storage, with per-operation
    /// failure injection for the delete/head contract tests.
    struct FailingBackend {
        name: &'static str,
        fail_delete: bool,
        fail_head: bool,
        inner: OpendalStorage,
    }
    impl FailingBackend {
        fn new(name: &'static str, fail_delete: bool, fail_head: bool) -> Self {
            Self {
                name,
                fail_delete,
                fail_head,
                inner: OpendalStorage::memory().unwrap(),
            }
        }
        fn err(&self) -> StorageError {
            StorageError::Backend {
                backend: self.name.to_string(),
                source: crate::error::BackendError::KeyVault("simulated".into()),
            }
        }
    }
    #[async_trait]
    impl Storage for FailingBackend {
        fn name(&self) -> &str {
            self.name
        }
        async fn put(
            &self,
            key: &StorageKey,
            body: Bytes,
            content_type: ContentType,
        ) -> Result<(), StorageError> {
            self.inner.put(key, body, content_type).await
        }
        async fn get(&self, key: &StorageKey) -> Result<Bytes, StorageError> {
            self.inner.get(key).await
        }
        async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
            if self.fail_delete {
                return Err(self.err());
            }
            self.inner.delete(key).await
        }
        async fn head(&self, key: &StorageKey) -> Result<Option<ObjectMetadata>, StorageError> {
            if self.fail_head {
                return Err(self.err());
            }
            self.inner.head(key).await
        }
        async fn list(
            &self,
            prefix: String,
            after: Option<String>,
            limit: usize,
        ) -> Result<Vec<ObjectMetadata>, StorageError> {
            self.inner.list(prefix, after, limit).await
        }
    }

    async fn put_direct(storage: &Arc<dyn Storage>, key: &StorageKey) {
        storage
            .put(key, Bytes::from_static(b"v"), ContentType::octet_stream())
            .await
            .unwrap();
    }

    /// try_put's budget pre-check: with a zero budget the backend is never
    /// invoked and the error is `BudgetExhausted` (redundancy.md, `put` step 1).
    #[tokio::test]
    async fn zero_budget_is_budget_exhausted_without_invoking_backends() {
        let primary = Arc::new(FlakyBackend::new("p", 0));
        let fallback = Arc::new(FlakyBackend::new("fb", 0));
        let r = RedundantStorage::new(
            primary.clone(),
            vec![fallback.clone()],
            vec![],
            Duration::ZERO,
        );
        let key = StorageKey::new("a.bin").unwrap();
        let err = r
            .put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap_err();
        assert!(
            matches!(err, StorageError::BudgetExhausted { .. }),
            "got {err:?}"
        );
        assert_eq!(primary.attempts.load(Ordering::SeqCst), 0);
        assert_eq!(fallback.attempts.load(Ordering::SeqCst), 0);
    }

    /// `delete` removes the object from the primary AND every fallback AND
    /// every replica, so a later `get` fallback can't resurrect it.
    #[tokio::test]
    async fn delete_removes_from_primary_fallbacks_and_replicas() {
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let replica: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let key = StorageKey::new("a.bin").unwrap();
        for s in [&primary, &fallback, &replica] {
            put_direct(s, &key).await;
        }
        let r = RedundantStorage::new(
            primary.clone(),
            vec![fallback.clone()],
            vec![replica.clone()],
            Duration::from_secs(5),
        );
        r.delete(&key).await.unwrap();
        for s in [&primary, &fallback, &replica] {
            assert!(s.head(&key).await.unwrap().is_none());
        }
    }

    /// Only a PRIMARY delete failure propagates; secondary failures are
    /// swallowed (redundancy.md D4) — and the secondaries are still attempted
    /// even when the primary fails.
    #[tokio::test]
    async fn delete_propagates_only_primary_failure() {
        let key = StorageKey::new("a.bin").unwrap();

        // Failing primary: the error surfaces, but the fallback copy dies too.
        let primary: Arc<dyn Storage> = Arc::new(FailingBackend::new("p", true, false));
        let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        put_direct(&fallback, &key).await;
        let r = RedundantStorage::new(
            primary,
            vec![fallback.clone()],
            vec![],
            Duration::from_secs(5),
        );
        let err = r.delete(&key).await.unwrap_err();
        assert!(matches!(err, StorageError::Backend { .. }), "got {err:?}");
        assert!(
            fallback.head(&key).await.unwrap().is_none(),
            "secondary delete must still run when the primary fails"
        );

        // Failing secondary: swallowed, primary deletion wins.
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        put_direct(&primary, &key).await;
        let fallback: Arc<dyn Storage> = Arc::new(FailingBackend::new("fb", true, false));
        let r = RedundantStorage::new(
            primary.clone(),
            vec![fallback],
            vec![],
            Duration::from_secs(5),
        );
        r.delete(&key).await.unwrap();
        assert!(primary.head(&key).await.unwrap().is_none());
    }

    /// Unlike `get`, `head` propagates backend errors immediately — from the
    /// primary and from fallbacks alike (redundancy.md read table).
    #[tokio::test]
    async fn head_propagates_backend_errors() {
        let key = StorageKey::new("a.bin").unwrap();

        let primary: Arc<dyn Storage> = Arc::new(FailingBackend::new("p", false, true));
        let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let r = RedundantStorage::new(primary, vec![fallback], vec![], Duration::from_secs(5));
        let err = r.head(&key).await.unwrap_err();
        assert!(matches!(err, StorageError::Backend { .. }), "got {err:?}");

        // Primary misses cleanly; the fallback's error still propagates.
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let fallback: Arc<dyn Storage> = Arc::new(FailingBackend::new("fb", false, true));
        let r = RedundantStorage::new(primary, vec![fallback], vec![], Duration::from_secs(5));
        let err = r.head(&key).await.unwrap_err();
        assert!(matches!(err, StorageError::Backend { .. }), "got {err:?}");
    }

    /// `head` returns `Ok(None)` when primary and fallbacks all miss cleanly,
    /// and the first `Some` wins.
    #[tokio::test]
    async fn head_first_some_wins_and_clean_misses_are_none() {
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let key = StorageKey::new("a.bin").unwrap();
        let r = RedundantStorage::new(
            primary,
            vec![fallback.clone()],
            vec![],
            Duration::from_secs(5),
        );
        assert!(r.head(&key).await.unwrap().is_none());
        put_direct(&fallback, &key).await;
        assert!(r.head(&key).await.unwrap().is_some());
    }

    /// `list` consults the primary namespace only (redundancy.md D5).
    #[tokio::test]
    async fn list_is_primary_only() {
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let replica: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        put_direct(&primary, &StorageKey::new("p.bin").unwrap()).await;
        put_direct(&fallback, &StorageKey::new("f.bin").unwrap()).await;
        put_direct(&replica, &StorageKey::new("r.bin").unwrap()).await;
        let r = RedundantStorage::new(
            primary,
            vec![fallback],
            vec![replica],
            Duration::from_secs(5),
        );
        let listed = r.list(String::new(), None, 10).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key.as_str(), "p.bin");
    }

    #[tokio::test]
    async fn get_falls_back_when_primary_missing() {
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let key = StorageKey::new("a.bin").unwrap();
        fallback
            .put(&key, Bytes::from_static(b"v"), ContentType::octet_stream())
            .await
            .unwrap();
        let r = RedundantStorage::new(primary, vec![fallback], vec![], Duration::from_secs(5));
        let got = r.get(&key).await.unwrap();
        assert_eq!(&got[..], b"v");
    }

    /// A ranged read follows the same primary-then-fallback order as `get`,
    /// and a key no backend holds is `NotFound`.
    #[tokio::test]
    async fn get_range_falls_back_when_primary_missing() {
        let primary: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let fallback: Arc<dyn Storage> = Arc::new(OpendalStorage::memory().unwrap());
        let key = StorageKey::new("a.bin").unwrap();
        fallback
            .put(
                &key,
                Bytes::from_static(b"abcdef"),
                ContentType::octet_stream(),
            )
            .await
            .unwrap();
        let r = RedundantStorage::new(primary, vec![fallback], vec![], Duration::from_secs(5));
        assert_eq!(&r.get_range(&key, 2, 3).await.unwrap()[..], b"cde");
        let missing = StorageKey::new("b.bin").unwrap();
        let err = r.get_range(&missing, 0, 1).await.unwrap_err();
        assert!(matches!(err, StorageError::NotFound { .. }), "{err:?}");
    }
}
