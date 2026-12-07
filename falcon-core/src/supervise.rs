//! Supervised restart (adr/0030, adr/0053).
//!
//! Every long-running task runs under [`supervise`]: a panic is caught at
//! the task's boundary, and a panic, an error or an exit nobody asked for
//! restarts the task after a jittered, exponentially growing delay. A task
//! failure degrades only its own component; nothing a task does exits the
//! process. [`spawn_supervised`] runs a process-wide worker this way until
//! shutdown.

use std::any::Any;
use std::future::Future;
use std::hash::{BuildHasher as _, Hasher as _};
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt as _;
use metrics::counter;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, Span, error, warn};

use crate::shutdown::GracefulShutdown;

/// The first restart delay of a supervised task.
pub const RESTART_INITIAL: Duration = Duration::from_secs(1);
/// The longest restart delay; a task that ran at least this long before
/// failing restarts from [`RESTART_INITIAL`] again.
pub const RESTART_MAX: Duration = Duration::from_secs(60);

/// `base` with equal jitter: a delay drawn uniformly from `[base / 2, base]`
/// by `entropy`. Half the delay is kept so a restart never comes at once,
/// and half is spread so tasks that failed together do not retry together.
#[must_use]
pub fn jittered(base: Duration, entropy: u64) -> Duration {
    let half = base / 2;
    let spread = u64::try_from((base - half).as_nanos()).unwrap_or(u64::MAX);
    let offset = match spread.checked_add(1) {
        Some(span) => entropy % span,
        None => entropy,
    };
    half + Duration::from_nanos(offset)
}

/// Exponential backoff with equal jitter ([`jittered`]).
#[derive(Debug, Clone)]
pub struct Backoff {
    initial: Duration,
    max: Duration,
    multiplier: f64,
    base: Duration,
    rng: u64,
}

impl Backoff {
    /// A backoff starting at `initial`, multiplied by `multiplier` after
    /// each delay and capped at `max`, seeded from the process's random
    /// hasher keys.
    #[must_use]
    pub fn new(initial: Duration, max: Duration, multiplier: f64) -> Self {
        let seed = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        Self::seeded(initial, max, multiplier, seed)
    }

    /// [`Self::new`] with a fixed seed, so a test sees a fixed sequence.
    #[must_use]
    pub fn seeded(initial: Duration, max: Duration, multiplier: f64, seed: u64) -> Self {
        Self {
            initial,
            max: max.max(initial),
            multiplier,
            base: initial,
            rng: seed,
        }
    }

    /// The next delay: the current base, jittered; the base then grows.
    pub fn next_delay(&mut self) -> Duration {
        let delay = jittered(self.base, self.next_entropy());
        self.base = Duration::try_from_secs_f64(self.base.as_secs_f64() * self.multiplier.max(1.0))
            .unwrap_or(self.max)
            .min(self.max);
        delay
    }

    /// Start again from the initial delay.
    pub fn reset(&mut self) {
        self.base = self.initial;
    }

    /// splitmix64: enough to spread retries, no dependency needed.
    fn next_entropy(&mut self) -> u64 {
        self.rng = self.rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// How a supervised run of a task ended, short of being stopped.
pub trait TaskExit {
    /// The failure to report, or `None` for a plain return.
    fn failure(self) -> Option<String>;
}

impl TaskExit for () {
    fn failure(self) -> Option<String> {
        None
    }
}

impl<T, E: std::fmt::Display> TaskExit for Result<T, E> {
    fn failure(self) -> Option<String> {
        self.err().map(|e| e.to_string())
    }
}

/// The message a panic carried, when it is a string.
#[must_use]
pub fn panic_message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a non-string payload")
}

/// Run the task `factory` makes until `stop` fires, restarting it after
/// a panic, an error or a return, each after `backoff`'s next delay. A
/// task that ran [`RESTART_MAX`] or longer before ending restarts from the
/// initial delay. `factory` returning `None` means the task cannot be made
/// again: supervision ends there, logged.
///
/// Restarts are counted in `falcon_task_restarts_total{task, cause}`,
/// `cause` being `panic`, `error` or `exit`.
pub async fn supervise<F, Fut>(
    name: &'static str,
    stop: CancellationToken,
    mut backoff: Backoff,
    mut factory: F,
) where
    F: FnMut() -> Option<Fut>,
    Fut: Future,
    Fut::Output: TaskExit,
{
    loop {
        if stop.is_cancelled() {
            return;
        }
        let started = tokio::time::Instant::now();
        // Scoped so the run's output, which need not be `Send`, is gone
        // before the backoff awaits.
        let cause = {
            let outcome = match std::panic::catch_unwind(AssertUnwindSafe(&mut factory)) {
                Ok(Some(task)) => AssertUnwindSafe(task).catch_unwind().await,
                Ok(None) => {
                    error!(
                        task = name,
                        "supervised task cannot be restarted; its component stays down"
                    );
                    return;
                }
                Err(panic) => Err(panic),
            };
            if stop.is_cancelled() {
                return;
            }
            exit_cause(name, outcome)
        };
        counter!("falcon_task_restarts_total", "task" => name, "cause" => cause).increment(1);
        if started.elapsed() >= RESTART_MAX {
            backoff.reset();
        }
        let delay = backoff.next_delay();
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(delay) => {}
        }
    }
}

/// Log how a run ended and name its cause for the restart counter.
fn exit_cause<O: TaskExit>(
    name: &'static str,
    outcome: Result<O, Box<dyn Any + Send>>,
) -> &'static str {
    match outcome {
        Ok(exit) => match exit.failure() {
            Some(err) => {
                error!(task = name, %err, "supervised task failed; restarting");
                "error"
            }
            None => {
                warn!(
                    task = name,
                    "supervised task exited unexpectedly; restarting"
                );
                "exit"
            }
        },
        Err(panic) => {
            error!(
                task = name,
                panic = panic_message(panic.as_ref()),
                "supervised task panicked; restarting"
            );
            "panic"
        }
    }
}

/// Spawn the process-wide worker `factory` makes, under [`supervise`] until
/// shutdown, in a `tracing` span named after `name`. The worker should
/// honour `shutdown.child_token()` itself; a return after shutdown is the
/// one exit that is not restarted.
#[track_caller]
pub fn spawn_supervised<F, Fut>(
    name: &'static str,
    shutdown: GracefulShutdown,
    mut factory: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future + Send + 'static,
    Fut::Output: TaskExit,
{
    let span = tracing::info_span!(parent: Span::current(), "supervised", task = name);
    let stop = shutdown.child_token();
    let backoff = Backoff::new(RESTART_INITIAL, RESTART_MAX, 2.0);
    tokio::spawn(supervise(name, stop, backoff, move || Some(factory())).instrument(span))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use proptest::prelude::*;

    use super::*;

    proptest! {
        /// A jittered delay lies in `[base / 2, base]`.
        #[test]
        fn jitter_keeps_half_and_spreads_half(nanos in 0u64..=u64::MAX / 2, entropy: u64) {
            let base = Duration::from_nanos(nanos);
            let delay = jittered(base, entropy);
            prop_assert!(delay >= base / 2 && delay <= base, "{delay:?} for {base:?}");
        }

        /// The base doubles to the cap, every delay jittered within it, and
        /// a reset starts again from the initial delay.
        #[test]
        fn backoff_grows_to_the_cap_and_resets(seed: u64) {
            let (initial, max) = (Duration::from_millis(100), Duration::from_secs(1));
            let mut backoff = Backoff::seeded(initial, max, 2.0, seed);
            let mut base = initial;
            for _ in 0..8 {
                let delay = backoff.next_delay();
                prop_assert!(delay >= base / 2 && delay <= base);
                base = (base * 2).min(max);
            }
            backoff.reset();
            prop_assert!(backoff.next_delay() <= initial);
        }
    }

    /// Two seeds spread the same failure over different delays.
    #[test]
    fn seeds_spread_retries() {
        let delays: std::collections::HashSet<Duration> = (0..16)
            .map(|seed| {
                Backoff::seeded(Duration::from_secs(1), Duration::from_secs(60), 2.0, seed)
                    .next_delay()
            })
            .collect();
        assert!(delays.len() > 1, "every seed waited the same {delays:?}");
    }

    fn quick() -> Backoff {
        Backoff::seeded(Duration::from_millis(10), Duration::from_millis(10), 1.0, 7)
    }

    /// A task that panics, fails and returns is restarted each time, and
    /// supervision ends when it is stopped.
    #[tokio::test(start_paused = true)]
    async fn panics_errors_and_returns_restart_the_task() {
        let runs = Arc::new(AtomicU32::new(0));
        let stop = CancellationToken::new();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let mut done_tx = Some(done_tx);
        let task = tokio::spawn(supervise("flaky", stop.clone(), quick(), {
            let runs = runs.clone();
            move || {
                let n = runs.fetch_add(1, Ordering::SeqCst);
                if n == 3
                    && let Some(tx) = done_tx.take()
                {
                    let _ = tx.send(());
                }
                Some(async move {
                    match n {
                        0 => panic!("first run panics"),
                        1 => Err("second run fails"),
                        _ => Ok(()),
                    }
                })
            }
        }));
        done_rx.await.unwrap();
        stop.cancel();
        task.await.unwrap();
        assert!(runs.load(Ordering::SeqCst) >= 4);
    }

    /// A factory that panics while making the task is contained too.
    #[tokio::test(start_paused = true)]
    async fn a_panicking_factory_is_retried() {
        let runs = Arc::new(AtomicU32::new(0));
        let stop = CancellationToken::new();
        let task = tokio::spawn(supervise("factory", stop.clone(), quick(), {
            let (runs, stop) = (runs.clone(), stop.clone());
            move || {
                if runs.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("factory panics");
                }
                stop.cancel();
                Some(async {})
            }
        }));
        task.await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// A task that cannot be made again ends supervision.
    #[tokio::test(start_paused = true)]
    async fn a_one_shot_task_is_not_restarted() {
        async fn one_shot() {
            panic!("one shot");
        }
        let mut once = Some(one_shot());
        supervise("once", CancellationToken::new(), quick(), move || {
            once.take()
        })
        .await;
    }

    /// A stopped supervisor returns once the task does, without restarting
    /// it, and a supervised worker never trips the process shutdown.
    #[tokio::test(start_paused = true)]
    async fn a_worker_ends_with_shutdown_and_never_causes_it() {
        let shutdown = GracefulShutdown::new();
        let runs = Arc::new(AtomicU32::new(0));
        let handle = spawn_supervised("worker", shutdown.clone(), {
            let (runs, token) = (runs.clone(), shutdown.child_token());
            move || {
                runs.fetch_add(1, Ordering::SeqCst);
                let token = token.clone();
                async move {
                    token.cancelled().await;
                }
            }
        });
        let failing = spawn_supervised("failing", shutdown.clone(), || async {
            Err::<(), _>("boom")
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            !shutdown.is_shutting_down(),
            "a failing worker must not stop the process"
        );
        shutdown.trigger();
        handle.await.unwrap();
        failing.await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }
}
