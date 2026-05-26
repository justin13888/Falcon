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
        f.debug_struct("RedundantStorage").field("inner", &self.inner).finish()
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
            Err(e) => {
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
                        .record(started.elapsed().as_secs_f64());
                    warn!(
                        backend = %backend_name,
                        tried = ?tried,
                        key = %key,
                        "primary failed; succeeded on fallback"
                    );
                    self.spawn_replicas(key.clone(), body, content_type);
                    return Ok(());
                }
                Err(e) => {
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

    #[instrument(skip(self), fields(key = %key))]
    async fn delete(&self, key: &StorageKey) -> Result<(), StorageError> {
        // Delete from primary AND all fallbacks/replicas to avoid resurrection.
        // We report failure only if the primary delete fails.
        let mut err = None;
        if let Err(e) = self.inner.primary.delete(key).await {
            err = Some(e);
        }
        for s in self.inner.fallbacks.iter().chain(self.inner.replicas.iter()) {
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

async fn try_put(
    storage: &dyn Storage,
    key: &StorageKey,
    body: Bytes,
    content_type: ContentType,
    budget: Duration,
    started: Instant,
) -> Result<(), StorageError> {
    let remaining = budget.checked_sub(started.elapsed()).unwrap_or_default();
    if remaining.is_zero() {
        return Err(StorageError::BudgetExhausted {
            key: key.as_str().to_string(),
            budget,
            elapsed: started.elapsed(),
        });
    }
    match tokio::time::timeout(remaining, storage.put(key, body, content_type)).await {
        Ok(r) => r,
        Err(_) => Err(StorageError::BudgetExhausted {
            key: key.as_str().to_string(),
            budget,
            elapsed: started.elapsed(),
        }),
    }
}

impl RedundantStorage {
    fn spawn_replicas(&self, key: StorageKey, body: Bytes, content_type: ContentType) {
        if self.inner.replicas.is_empty() {
            return;
        }
        let replicas = self.inner.replicas.clone();
        tokio::spawn(async move {
            for replica in &replicas {
                let backend_name = replica.name().to_string();
                let started = Instant::now();
                match replica
                    .put(&key, body.clone(), content_type.clone())
                    .await
                {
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
            }
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use async_trait::async_trait;
    use bytes::Bytes;

    use super::*;
    use crate::storage::{ContentType, ObjectMetadata, Storage, StorageKey};
    use crate::OpendalStorage;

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
        async fn head(
            &self,
            _key: &StorageKey,
        ) -> Result<Option<ObjectMetadata>, StorageError> {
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
        let r = RedundantStorage::new(
            primary,
            vec![fallback],
            vec![],
            Duration::from_secs(5),
        );
        let key = StorageKey::new("a.bin").unwrap();
        let err = r
            .put(&key, Bytes::from_static(b"x"), ContentType::octet_stream())
            .await
            .unwrap_err();
        assert!(matches!(err, StorageError::AllBackendsFailed { .. }), "got {err:?}");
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
}
