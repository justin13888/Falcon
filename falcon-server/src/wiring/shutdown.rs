//! Waiting for a stopped generation's tasks.

use falcon_core::await_with_timeout;
use tracing::warn;

/// How long a drain waits for tasks to finish.
pub(super) const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Wait a bounded time for a stopped generation's tasks. One that does
/// not finish is reported and left running out its cancellation.
pub(super) async fn drain(handles: Vec<tokio::task::JoinHandle<()>>) {
    let left = await_with_timeout(handles, DRAIN_TIMEOUT).await;
    if left > 0 {
        warn!(left, "some tasks of the previous generation did not drain");
    }
}
