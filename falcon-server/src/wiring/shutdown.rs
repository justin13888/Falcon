//! Waiting for a stopped generation's tasks.

use std::time::Duration;

use falcon_core::await_with_timeout;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::warn;

/// How long a drain waits for tasks to finish.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the process takes to stop at most, from the signal to the WAL
/// checkpoint: the cameras' chains first, for up to
/// [`CHAIN_DRAIN_TIMEOUT`](crate::camera_registry::CHAIN_DRAIN_TIMEOUT), then
/// every other task in what is left, never less than 10 s. What a container
/// is given to stop in must be longer (`terminationGracePeriodSeconds` in the
/// chart, `stop_grace_period` in compose).
pub(super) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(40);

/// Wait for `handles` until `deadline`. Returns how many did not finish.
pub(super) async fn drain_until(handles: Vec<JoinHandle<()>>, deadline: Instant) -> usize {
    await_with_timeout(handles, deadline.saturating_duration_since(Instant::now())).await
}

/// Wait a bounded time for a stopped generation's tasks. One that does
/// not finish is reported and left running out its cancellation.
pub(super) async fn drain(handles: Vec<JoinHandle<()>>) {
    let left = await_with_timeout(handles, DRAIN_TIMEOUT).await;
    if left > 0 {
        warn!(left, "some tasks of the previous generation did not drain");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::camera_registry::CHAIN_DRAIN_TIMEOUT;

    /// The seconds after `key` in a file under `deploy/`.
    fn seconds(file: &str, key: &str) -> Duration {
        let path = format!("{}/../deploy/{file}", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path).unwrap();
        let value = text
            .lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .unwrap_or_default();
        // A key that is not set fails to parse.
        Duration::from_secs(value.trim().trim_end_matches('s').parse().unwrap())
    }

    /// Cameras that take all of their time leave the other tasks the rest
    /// of the one deadline, and not a drain of their own on top.
    #[tokio::test(start_paused = true)]
    async fn one_deadline_bounds_the_whole_drain() {
        assert!(SHUTDOWN_TIMEOUT >= CHAIN_DRAIN_TIMEOUT + Duration::from_secs(10));
        let hung = || tokio::spawn(std::future::pending::<()>());
        let start = Instant::now();
        let deadline = start + SHUTDOWN_TIMEOUT;
        assert_eq!(await_with_timeout([hung()], CHAIN_DRAIN_TIMEOUT).await, 1);
        assert_eq!(drain_until(vec![hung()], deadline).await, 1);
        let took = start.elapsed();
        assert!(took >= SHUTDOWN_TIMEOUT, "{took:?}");
        assert!(took < SHUTDOWN_TIMEOUT + Duration::from_secs(1), "{took:?}");
    }

    /// What ships must not kill a server that is still storing footage:
    /// after the longest drain, the WAL checkpoint needs time too.
    #[test]
    fn every_deployment_outwaits_the_longest_drain() {
        for (file, key) in [
            ("helm/falcon/values.yaml", "terminationGracePeriodSeconds:"),
            ("compose.yaml", "stop_grace_period:"),
        ] {
            let grace = seconds(file, key);
            assert!(
                grace >= SHUTDOWN_TIMEOUT + Duration::from_secs(15),
                "{file} allows {grace:?} for a drain of up to {SHUTDOWN_TIMEOUT:?}"
            );
        }
    }
}
