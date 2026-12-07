//! Cooperative graceful shutdown.
//!
//! A single root [`GracefulShutdown`] is constructed in `falcon-server::main`
//! and every long-running task is given a child [`tokio_util::sync::CancellationToken`]
//! (via `child_token`). Tasks must select on `token.cancelled()` and unwind
//! cleanly when it fires.
//!
//! [`crate::spawn_supervised`] is the canonical way to start such a task: a
//! panic, failure or early exit restarts it (adr/0054), and only a signal or
//! a fatal boot step trips the root.

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

#[derive(Clone, Debug)]
pub struct GracefulShutdown {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    root: CancellationToken,
}

impl GracefulShutdown {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                root: CancellationToken::new(),
            }),
        }
    }

    /// A token whose `cancelled()` future fires when shutdown is requested.
    /// Tasks should use this to break their main loops.
    #[must_use]
    pub fn child_token(&self) -> CancellationToken {
        self.inner.root.child_token()
    }

    /// A shutdown scope nested in this one: it fires when this one does,
    /// and triggering it fires it alone. The server runs each runtime
    /// generation under one, so a settings change can drain that generation
    /// while the process keeps running (adr/0046); the caller decides
    /// whether a child that fired on its own takes the parent down too.
    #[must_use]
    pub fn child(&self) -> Self {
        Self {
            inner: Arc::new(Inner {
                root: self.inner.root.child_token(),
            }),
        }
    }

    /// True iff shutdown has been requested.
    #[must_use]
    pub fn is_shutting_down(&self) -> bool {
        self.inner.root.is_cancelled()
    }

    /// Trip the root token. Idempotent.
    pub fn trigger(&self) {
        if !self.inner.root.is_cancelled() {
            info!("graceful shutdown triggered");
            self.inner.root.cancel();
        }
    }

    /// Block the calling task until shutdown is requested.
    pub async fn wait(&self) {
        self.inner.root.cancelled().await;
    }
}

impl Default for GracefulShutdown {
    fn default() -> Self {
        Self::new()
    }
}

/// Wait up to `timeout` for the futures returned by `joins` to complete after
/// shutdown is triggered. Returns the number of tasks that did NOT finish in
/// time so the caller can decide whether to escalate.
pub async fn await_with_timeout(
    joins: impl IntoIterator<Item = JoinHandle<()>>,
    timeout: Duration,
) -> usize {
    let joins: Vec<_> = joins.into_iter().collect();
    let count = joins.len();
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let all = futures::future::join_all(joins.into_iter().map(|join| {
        let completed = completed.clone();
        async move {
            let r = join.await;
            completed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            r
        }
    }));
    match tokio::time::timeout(timeout, all).await {
        Ok(results) => {
            for r in &results {
                if let Err(err) = r {
                    error!(?err, "task did not exit cleanly");
                }
            }
            0
        }
        Err(_) => {
            let pending = count - completed.load(std::sync::atomic::Ordering::SeqCst);
            warn!(
                pending,
                timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                "shutdown timed out waiting for tasks"
            );
            pending
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// A child scope follows its parent down, but triggering it leaves the
    /// parent running (adr/0046 runtime generations).
    #[test]
    fn a_child_scope_fires_with_its_parent_and_alone() {
        let parent = GracefulShutdown::new();
        let child = parent.child();
        let grandchild_token = child.child_token();
        child.trigger();
        assert!(child.is_shutting_down());
        assert!(grandchild_token.is_cancelled());
        assert!(
            !parent.is_shutting_down(),
            "a child must not fire its parent"
        );

        let second = parent.child();
        parent.trigger();
        assert!(second.is_shutting_down(), "a parent fires every child");
    }

    #[tokio::test]
    async fn trigger_wakes_child_token() {
        let s = GracefulShutdown::new();
        let token = s.child_token();
        let s2 = s.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            s2.trigger();
        });
        token.cancelled().await;
        assert!(s.is_shutting_down());
    }

    #[tokio::test]
    async fn child_token_does_not_outlive_shutdown() {
        let s = GracefulShutdown::new();
        let token = s.child_token();
        let saw = Arc::new(AtomicBool::new(false));
        let saw_clone = saw.clone();
        let task = tokio::spawn(async move {
            token.cancelled().await;
            saw_clone.store(true, Ordering::SeqCst);
        });
        s.trigger();
        task.await.unwrap();
        assert!(saw.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn await_with_timeout_reports_pending() {
        let s = GracefulShutdown::new();
        let token = s.child_token();
        let handle = tokio::spawn(async move {
            // Never finishes.
            token.cancelled().await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        s.trigger();
        let pending = await_with_timeout([handle], Duration::from_secs(1)).await;
        assert_eq!(pending, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn await_with_timeout_counts_only_unfinished() {
        // Three tasks: two finish promptly, one hangs past the timeout.
        // await_with_timeout must report exactly the one still pending.
        let quick_a = tokio::spawn(async {});
        let quick_b = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(10)).await;
        });
        let hung = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        let pending = await_with_timeout([quick_a, quick_b, hung], Duration::from_secs(1)).await;
        assert_eq!(pending, 1);
    }
}
