//! The pull-point session that feeds the gate.

use std::sync::Arc;

use falcon_core::CameraId;
use falcon_ingest::{MotionNotification, OnvifClient, OnvifError, SubscriptionTerm};
use jiff::Timestamp;
use metrics::{counter, gauge};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use super::timing::{
    MIN_EMPTY_POLL_INTERVAL, SUBSCRIPTION_TERMINATION, effective_term, poll_budget, renew_after,
    retry_delay,
};
use super::{FEED_LOST_FAILURES, OnvifMotionSink, SILENCE_WARN_AFTER};

/// Most notifications one `PullMessages` response may carry.
const MESSAGE_LIMIT: u32 = 32;

/// Drives one camera's pull-point subscription for the process lifetime,
/// delivering what it pulls to `sink`.
///
/// Runs as a supervised task ([core/shutdown.md]); `cancel` ends it, and it
/// unsubscribes on the way out so the device can release its queue rather
/// than holding it until expiry. A clone subscribes afresh, so a supervisor
/// can run it again after a failure.
#[derive(Clone)]
pub struct OnvifMotionSource {
    client: OnvifClient,
    camera: String,
    sink: Arc<dyn OnvifMotionSink>,
}

impl std::fmt::Debug for OnvifMotionSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnvifMotionSource")
            .field("camera", &self.camera)
            .finish_non_exhaustive()
    }
}

impl OnvifMotionSource {
    /// Bind a client and a sink. No I/O happens until [`run`](Self::run).
    #[must_use]
    pub fn new(camera_id: CameraId, client: OnvifClient, sink: Arc<dyn OnvifMotionSink>) -> Self {
        Self {
            client,
            camera: camera_id.to_string(),
            sink,
        }
    }

    /// Subscribe, pull, renew, and re-subscribe until cancelled.
    pub async fn run(self, cancel: CancellationToken) {
        let mut consecutive_failures: u32 = 0;

        loop {
            if cancel.is_cancelled() {
                return;
            }
            match self.session(&cancel, &mut consecutive_failures).await {
                SessionOutcome::Cancelled => return,
                SessionOutcome::Failed(err) => {
                    consecutive_failures += 1;
                    gauge!("falcon_onvif_subscription_up", "camera" => self.camera.clone()).set(0);
                    warn!(
                        camera = %self.camera,
                        error = %err,
                        consecutive_failures,
                        "ONVIF event subscription failed; retrying"
                    );
                    if consecutive_failures >= FEED_LOST_FAILURES {
                        self.sink.feed_lost();
                    }
                }
            }

            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(retry_delay(consecutive_failures)) => {}
            }
        }
    }

    /// One subscription's whole life. Returns only when cancelled or when
    /// the subscription is unusable.
    async fn session(
        &self,
        cancel: &CancellationToken,
        consecutive_failures: &mut u32,
    ) -> SessionOutcome {
        // Resolve the Events XAddr per session rather than once at
        // construction: a device that reboots may move it, and a session is
        // long enough that one extra GetCapabilities is free. A device that
        // will not answer capabilities still gets a subscription attempt at
        // the device-service URL, which is where many of them serve events
        // anyway — the attempt itself is the better test.
        let mut client = self.client.clone();
        if let Err(err) = client.resolve_service_endpoints().await {
            debug!(camera = %self.camera, error = %err,
                "GetCapabilities failed; subscribing at the device-service url");
        }
        let subscription = match client
            .create_pull_point_subscription(SUBSCRIPTION_TERMINATION)
            .await
        {
            Ok(subscription) => subscription,
            Err(err) => return SessionOutcome::Failed(err),
        };
        info!(camera = %self.camera, address = %subscription.address,
            "ONVIF pull-point subscription established");
        gauge!("falcon_onvif_subscription_up", "camera" => self.camera.clone()).set(1);

        // The device's grant, not our request, is what expires.
        let mut term = effective_term(
            SUBSCRIPTION_TERMINATION,
            SubscriptionTerm {
                termination_time: subscription.termination_time,
                current_time: subscription.current_time,
            },
        );
        let mut renew_at = Instant::now() + renew_after(term);
        let subscribed_at = Instant::now();
        let mut silence_warned = false;
        let mut delivered_any = false;
        // Whether a poll has actually returned this session. See the reset
        // below for why establishing a subscription is not enough.
        let mut healthy = false;
        let outcome = loop {
            if cancel.is_cancelled() {
                break SessionOutcome::Cancelled;
            }
            if Instant::now() >= renew_at {
                match self
                    .client
                    .renew_subscription(&subscription, SUBSCRIPTION_TERMINATION)
                    .await
                {
                    // A device may cap a renewal shorter than the
                    // subscription it first granted, so the schedule is
                    // re-derived from what this renewal actually gave rather
                    // than assumed constant from the create.
                    Ok(granted) => {
                        term = effective_term(SUBSCRIPTION_TERMINATION, granted);
                        renew_at = Instant::now() + renew_after(term);
                    }
                    Err(err) => break SessionOutcome::Failed(err),
                }
            }

            let started = Instant::now();
            let budget = poll_budget(renew_at.saturating_duration_since(started));
            let pull = tokio::select! {
                () = cancel.cancelled() => break SessionOutcome::Cancelled,
                pull = client.pull_messages(&subscription, budget, MESSAGE_LIMIT) => pull,
            };
            // Checked for every poll outcome, not just an empty batch. A
            // device that lets the long poll expire takes the `Timeout` arm
            // below — the code's own comment calls that "the steady state of
            // a still scene" — so a factory-state camera whose events never
            // come would otherwise never reach this and would record
            // continuously with no diagnostic at all.
            // Skipped when this very poll carried notifications: `delivered_any`
            // is only set once the batch below is handled, so checking it
            // alone would log "has delivered nothing" with a camera's first
            // notification already in hand.
            let carried_notifications = matches!(&pull, Ok(n) if !n.is_empty());
            // A subscription that establishes proves only that the device
            // accepts `CreatePullPointSubscription`. It is not evidence of a
            // live feed: an expired subscription, an events service that
            // implements Create but not Pull, and an auth regression after a
            // firmware update all keep answering Create forever while
            // delivering nothing. Clearing the failure history there made
            // `FEED_LOST_FAILURES` unreachable — the counter was zeroed by
            // the very call that proves nothing — so a gated camera that had
            // delivered once stayed dark indefinitely with no diagnostic.
            // A long poll that expires counts: that is a quiet camera
            // answering, which is exactly what a healthy feed looks like.
            // A transport error is deliberately not "answered". A middlebox
            // that resets every long poll is a feed this camera cannot gate
            // on, even though each individual request reached the device, so
            // failing open with the loud warning attached is the outcome
            // wanted — recording more, and saying why.
            let pull_answered = matches!(&pull, Ok(_) | Err(OnvifError::Timeout { .. }));
            if pull_answered && !healthy {
                healthy = true;
                *consecutive_failures = 0;
                self.sink.feed_restored();
            }
            if !delivered_any
                && !carried_notifications
                && !silence_warned
                && subscribed_at.elapsed() >= SILENCE_WARN_AFTER
            {
                silence_warned = true;
                counter!("falcon_onvif_silent_subscriptions_total",
                    "camera" => self.camera.clone())
                .increment(1);
                warn!(
                    camera = %self.camera,
                    seconds = SILENCE_WARN_AFTER.as_secs(),
                    "ONVIF event subscription is established but has delivered nothing. This is \
                     normal for a still scene, but it is also what a camera with no motion rule \
                     enabled looks like — and until a first notification arrives this camera \
                     records continuously. Remedy: enable a motion rule (commonly \
                     CellMotionDetector) in the camera's own configuration"
                );
            }
            match pull {
                Ok(notifications) if notifications.is_empty() => {
                    let elapsed = started.elapsed();
                    if elapsed < MIN_EMPTY_POLL_INTERVAL {
                        tokio::select! {
                            () = cancel.cancelled() => break SessionOutcome::Cancelled,
                            () = tokio::time::sleep(MIN_EMPTY_POLL_INTERVAL - elapsed) => {}
                        }
                    }
                }
                Ok(notifications) => {
                    delivered_any = true;
                    self.deliver(&notifications);
                }
                // A device that answers a long poll with a timeout is
                // quiet, not broken — the poll expiring empty-handed is the
                // steady state of a still scene.
                Err(OnvifError::Timeout { .. }) => {
                    debug!(camera = %self.camera, "ONVIF pull-point long poll expired; re-polling");
                }
                Err(err) => break SessionOutcome::Failed(err),
            }
        };

        // Best-effort teardown: the device reclaims the queue at expiry
        // anyway, so a failure here is not worth reporting as the session's
        // outcome.
        let _ = client.unsubscribe(&subscription).await;
        gauge!("falcon_onvif_subscription_up", "camera" => self.camera.clone()).set(0);
        outcome
    }

    fn deliver(&self, notifications: &[MotionNotification]) {
        for notification in notifications {
            debug!(
                camera = %self.camera,
                topic = %notification.topic,
                active = notification.active,
                "ONVIF motion notification"
            );
            self.sink.motion(notification.active, Timestamp::now());
        }
    }
}

enum SessionOutcome {
    Cancelled,
    Failed(OnvifError),
}
