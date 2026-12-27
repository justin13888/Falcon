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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::camera_registry::CHAIN_DRAIN_TIMEOUT;

    /// The seconds after `key` in a file under `deploy/`.
    fn seconds(file: &str, key: &str) -> Duration {
        let path = format!("{}/../deploy/{file}", env!("CARGO_MANIFEST_DIR"));
        let text = std::fs::read_to_string(&path).unwrap();
        let value = text
            .lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .unwrap_or_else(|| panic!("{path} sets no {key}"));
        Duration::from_secs(value.trim().trim_end_matches('s').parse().unwrap())
    }

    /// What ships must not kill a server that is still storing footage:
    /// after the longest drain, the WAL checkpoint needs time too.
    #[test]
    fn every_deployment_outwaits_the_longest_drain() {
        let longest = CHAIN_DRAIN_TIMEOUT + DRAIN_TIMEOUT;
        for (file, key) in [
            ("helm/falcon/values.yaml", "terminationGracePeriodSeconds:"),
            ("compose.yaml", "stop_grace_period:"),
        ] {
            let grace = seconds(file, key);
            assert!(
                grace >= longest + Duration::from_secs(15),
                "{file} allows {grace:?} for a drain of up to {longest:?}"
            );
        }
    }
}
