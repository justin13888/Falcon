//! Whether anyone is watching a stream. HLS has no connection to close, so a
//! viewer is known only by its requests.

use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

/// How long after its last request a stream still counts as watched: longer
/// than a player goes between two requests, a paused tab's included.
const LINGER: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(super) struct Demand {
    on_demand: bool,
    until: watch::Sender<Option<Instant>>,
}

impl Demand {
    pub(super) fn new(on_demand: bool) -> Self {
        Self {
            on_demand,
            until: watch::Sender::new(None),
        }
    }

    /// Someone asked for the stream.
    pub(super) fn touch(&self) {
        if self.on_demand {
            self.until.send_replace(Some(Instant::now() + LINGER));
        }
    }

    pub(super) fn wanted(&self) -> bool {
        !self.on_demand || self.until.borrow().is_some_and(|t| t > Instant::now())
    }

    pub(super) async fn until_wanted(&self) {
        let mut until = self.until.subscribe();
        while !self.wanted() {
            // The sender is `self`, so this only fails with it gone.
            if until.changed().await.is_err() {
                return;
            }
        }
    }

    pub(super) async fn until_idle(&self) {
        if !self.on_demand {
            return std::future::pending().await;
        }
        loop {
            // Requests may push the deadline on while this sleeps, so it is
            // read again on waking.
            let deadline = *self.until.borrow();
            match deadline {
                Some(t) if t > Instant::now() => tokio::time::sleep_until(t).await,
                _ => return,
            }
        }
    }
}
