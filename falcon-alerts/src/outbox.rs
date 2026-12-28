//! The delivery outbox worker (adr/0072): sends each pending delivery,
//! retrying failures with exponential backoff until one succeeds, the
//! receiver refuses it for good, or the attempts run out. A test
//! notification's delivery gets one attempt, and is sent only once no
//! rule's delivery is waiting.

use std::sync::Arc;
use std::time::Duration;

use falcon_core::{AlertOutbox, Clock, DueDelivery, PortError};
use futures::StreamExt as _;
use jiff::SignedDuration;
use metrics::counter;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::send::{Outcome, Sender};

/// Attempts a delivery gets before it fails for good.
pub const MAX_ATTEMPTS: u32 = 10;
/// The wait after the first failed attempt; each further one doubles it.
pub const FIRST_RETRY: SignedDuration = SignedDuration::from_secs(10);
/// The longest wait between two attempts.
pub const MAX_RETRY: SignedDuration = SignedDuration::from_hours(1);
/// How long a claimed delivery is withheld from other workers. Longer than
/// an attempt can take, so a worker that dies mid-attempt only delays it.
pub const LEASE: SignedDuration = SignedDuration::from_secs(60);
/// Deliveries read per pass.
pub const BATCH: u32 = 32;
/// Attempts in flight at once.
pub const CONCURRENCY: usize = 8;
/// How often the outbox is read when nothing wakes it.
pub const POLL: Duration = Duration::from_secs(5);
/// How long notifications, and their deliveries, are kept.
pub const RETENTION: SignedDuration = SignedDuration::from_hours(30 * 24);
/// How often notifications past [`RETENTION`] are pruned.
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);

/// The wait before the next attempt after `attempts` failed ones, or
/// `None` once they are spent: 10 s, 20 s, 40 s, … up to an hour.
#[must_use]
pub fn retry_delay(attempts: u32) -> Option<SignedDuration> {
    if attempts == 0 || attempts >= MAX_ATTEMPTS {
        return None;
    }
    let doublings = attempts.saturating_sub(1).min(16);
    let delay = FIRST_RETRY.checked_mul(1 << doublings).unwrap_or(MAX_RETRY);
    Some(delay.min(MAX_RETRY))
}

/// Drains the outbox. A clone drains the same outbox, so a supervisor can
/// run it again after a failure.
#[derive(Clone)]
pub struct OutboxWorker {
    outbox: Arc<dyn AlertOutbox>,
    sender: Arc<dyn Sender>,
    clock: Arc<dyn Clock>,
    wake: Arc<Notify>,
}

impl std::fmt::Debug for OutboxWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboxWorker").finish_non_exhaustive()
    }
}

impl OutboxWorker {
    #[must_use]
    pub fn new(
        outbox: Arc<dyn AlertOutbox>,
        sender: Arc<dyn Sender>,
        clock: Arc<dyn Clock>,
        wake: Arc<Notify>,
    ) -> Self {
        Self {
            outbox,
            sender,
            clock,
            wake,
        }
    }

    /// Attempt every delivery due now, up to [`BATCH`]. Returns how many
    /// were read, so a caller that read a full batch goes again.
    ///
    /// # Errors
    ///
    /// When the outbox cannot be read. A failure recording one attempt's
    /// outcome is logged: the lease lapses and the delivery is attempted
    /// again.
    pub async fn drain_once(&self) -> Result<usize, PortError> {
        let now = self.clock.now();
        let due = self.outbox.due(now, BATCH).await?;
        let read = due.len();
        futures::stream::iter(due)
            .for_each_concurrent(CONCURRENCY, |d| async move {
                if let Err(e) = self.attempt(&d).await {
                    warn!(error = %e, alert_delivery_id = %d.delivery.id,
                        "alert delivery outcome not recorded; retrying after its lease");
                }
            })
            .await;
        Ok(read)
    }

    async fn attempt(&self, d: &DueDelivery) -> Result<(), PortError> {
        let now = self.clock.now();
        let lease_until = now.checked_add(LEASE).unwrap_or(now);
        if !self
            .outbox
            .claim(d.delivery.id, d.delivery.next_attempt_at, lease_until)
            .await?
        {
            return Ok(());
        }
        let attempts = d.delivery.attempts.saturating_add(1);
        let kind = d.channel.kind.as_str();
        let outcome = self.sender.send(d, now).await;
        let done = self.clock.now();
        let result = match &outcome {
            Outcome::Delivered => {
                self.outbox.delivered(d.delivery.id, attempts, done).await?;
                "delivered"
            }
            Outcome::Retry(error) => {
                // A test checks reachability now; retrying one only
                // occupies the outbox.
                let retry_at = if d.notification.test {
                    None
                } else {
                    retry_delay(attempts).and_then(|delay| done.checked_add(delay).ok())
                };
                self.outbox
                    .failed(d.delivery.id, attempts, retry_at, error)
                    .await?;
                if retry_at.is_some() {
                    "retry"
                } else {
                    "failed"
                }
            }
            Outcome::Gone => {
                self.outbox.drop_channel(d.channel.id).await?;
                info!(alert_channel_id = %d.channel.id, channel = kind,
                    "the browser's subscription has ended; its channel is removed");
                "gone"
            }
            Outcome::Reject(error) => {
                self.outbox
                    .failed(d.delivery.id, attempts, None, error)
                    .await?;
                "failed"
            }
        };
        if !matches!(result, "delivered" | "gone") {
            warn!(alert_delivery_id = %d.delivery.id, channel = kind, attempts, ?outcome,
                "alert delivery attempt failed");
        }
        counter!("falcon_alerts_delivery_attempts_total", "channel" => kind, "result" => result)
            .increment(1);
        Ok(())
    }

    /// Drain the outbox whenever woken, and every [`POLL`] otherwise, until
    /// `cancel` fires; prune notifications past [`RETENTION`] hourly.
    pub async fn run(self, cancel: CancellationToken) {
        info!("alert outbox started");
        let mut prune = tokio::time::interval(PRUNE_INTERVAL);
        prune.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            loop {
                match self.drain_once().await {
                    Ok(read) if read == BATCH as usize => {}
                    Ok(_) => break,
                    Err(e) => {
                        warn!(error = %e, "alert outbox read failed");
                        break;
                    }
                }
                if cancel.is_cancelled() {
                    break;
                }
            }
            tokio::select! {
                () = cancel.cancelled() => break,
                () = self.wake.notified() => {}
                () = self.clock.sleep(POLL) => {}
                _ = prune.tick() => self.prune().await,
            }
        }
        info!("alert outbox stopped");
    }

    async fn prune(&self) {
        let Ok(cutoff) = self.clock.now().checked_sub(RETENTION) else {
            return;
        };
        match self.outbox.prune_before(cutoff).await {
            Ok(0) => {}
            Ok(pruned) => info!(pruned, "pruned expired alert notifications"),
            Err(e) => warn!(error = %e, "alert notification prune failed"),
        }
    }
}

#[cfg(test)]
mod tests;
