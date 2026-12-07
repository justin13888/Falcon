//! Device-side motion from an ONVIF pull-point subscription
//! ([stream/recording.md] "ONVIF-triggered force-open", [stream/onvif.md]).
//!
//! The camera's own detector is a genuinely different sensor from Falcon's
//! luma analysis: it sees the full-rate stream rather than keyframes, it
//! often uses PIR or vendor rules Falcon cannot reproduce, and — decisively —
//! it works on cameras Falcon cannot decode at all. So it is wired in two
//! shapes rather than one:
//!
//! - **As a trigger.** Where a decoding gate exists, a motion notification
//!   forces it open for a cooldown, exactly as a qualifying sound event does
//!   ([cv/audio.md] "Audio-triggered recording"). Visual analysis stays in
//!   charge; the device only ever adds recording, never removes it.
//! - **As the gate.** Where no decoding gate can run — the camera is not in
//!   motion mode, or the camera's codec is undecodable on the selected backend, the
//!   case that today latches `LumaDeltaGate` fail-open and records
//!   continuously ([stream/recording.md] D11) — [`OnvifMotionGate`] *is* the
//!   gate. An H.265 camera on a CPU-only host goes from "records 24/7" to
//!   "records when the camera says something moved", which is the whole
//!   point of the subscription existing.
//!
//! The driver never fails a camera. A subscription that cannot be
//! established, or that dies mid-flight, latches the gate open and keeps
//! retrying: recording too much is a cost, recording nothing is a lost
//! incident.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use metrics::{counter, gauge};
use parking_lot::Mutex;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use falcon_core::CameraId;
use jiff::Timestamp;

use falcon_ingest::{MotionNotification, OnvifClient, OnvifError, SubscriptionTerm};
use falcon_media::MediaFrame;
use falcon_media::{MotionDecision, MotionGate, StreamError};

use super::windows::{ArrivalWindows, after};

/// How long a subscription is asked to live, and the renewal cadence derived
/// from it. Short enough that a Falcon crash frees the device's queue
/// promptly, long enough that renewal is not chatty.
const SUBSCRIPTION_TERMINATION: Duration = Duration::from_secs(60);

/// Renew once less than this remains of the subscription's life.
const RENEW_MARGIN: Duration = Duration::from_secs(20);

/// How long the device may hold a `PullMessages` request open waiting for an
/// event. Long-polling is the point: a short timeout turns the subscription
/// into a polling loop.
const PULL_TIMEOUT: Duration = Duration::from_secs(20);

/// Most notifications one `PullMessages` response may carry.
const MESSAGE_LIMIT: u32 = 32;

/// Floor on the interval between two empty polls. A conforming device holds
/// a `PullMessages` request open for the whole timeout, so this never
/// applies to one; a device that answers an empty queue instantly instead
/// would otherwise turn the long poll into a spin loop against its own HTTP
/// stack. Only empty responses wait — a queue with events in it is drained
/// at full speed.
const MIN_EMPTY_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Backoff bounds for re-establishing a lost subscription.
const RETRY_INITIAL: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// Floor for a subscription term. A device that grants nothing usable — a
/// termination time already in the past, or seconds away — would otherwise
/// drive the renewal lead to zero and spin.
const MIN_SUBSCRIPTION_TERM: Duration = Duration::from_secs(2);

/// Floor for a single poll's budget, so shortening it against an imminent
/// renewal can never degenerate into a busy loop.
const MIN_POLL_BUDGET: Duration = Duration::from_secs(1);

/// How long after establishing or renewing a subscription granted for `term`
/// the next renewal falls due.
///
/// The lead is [`RENEW_MARGIN`], but never more than half the term: a device
/// is free to grant less than we asked for, and 10 s is a common firmware
/// minimum. Subtracting a flat 20 s from that leaves no lead at all, so
/// renewal fell due the instant the subscription opened.
fn renew_after(term: Duration) -> Duration {
    term.saturating_sub(RENEW_MARGIN.min(term / 2))
}

/// The subscription term actually in force.
///
/// `requested` is what we asked for; a device may grant less, and the grant is
/// what expires. The grant is measured on the device's own clock when it sent
/// one ([`SubscriptionTerm::remaining`]), because surveillance hardware
/// routinely runs without a working RTC: a camera an hour behind reports a
/// termination time in our past, and reading that as "already expired" would
/// collapse the term to its floor and renew at 1 Hz forever.
///
/// A device that named no termination — or named one we cannot read, which
/// on a clockless device is the same thing — keeps our own cadence. A grant
/// we *can* read is clamped below, because a term of milliseconds is not a
/// reason to spin.
fn effective_term(requested: Duration, granted: SubscriptionTerm) -> Duration {
    granted.remaining().map_or(requested, |remaining| {
        remaining.clamp(MIN_SUBSCRIPTION_TERM, requested)
    })
}

/// How long this poll asks the *device* to hold the request.
///
/// A long poll occupies the loop and the renewal check only runs between
/// polls, so a full-length poll starting just before the deadline returned
/// after the subscription had already expired. Bounding the ask by the time
/// left closes most of that, but not all of it: the HTTP deadline is this
/// budget plus the client's own request timeout, so a device that stops
/// answering mid-poll still overshoots by that much.
fn poll_budget(until_renew: Duration) -> Duration {
    PULL_TIMEOUT.min(until_renew).max(MIN_POLL_BUDGET)
}

/// Doubling retry delay for the `n`th consecutive session failure.
///
/// Derived from the failure count rather than carried in a separate
/// accumulator. `session` zeroes that count once a poll answers, so a camera
/// healthy since its last blip retries from [`RETRY_INITIAL`] instead of
/// inheriting an hours-old ceiling. A carried accumulator could not express
/// that: the only path to the doubling site is a failure, which has just
/// incremented the count, so the branch meant to reset the delay was
/// unreachable and the ceiling was permanent for the process lifetime.
fn retry_delay(consecutive_failures: u32) -> Duration {
    let doublings = consecutive_failures.saturating_sub(1).min(16);
    RETRY_INITIAL
        .saturating_mul(2u32.saturating_pow(doublings))
        .min(RETRY_MAX)
}

/// Consecutive subscription failures tolerated before the gate is declared
/// starved and latches open. One is a blip; three in a row spanning the
/// backoff schedule is a camera whose events are not coming back soon.
const FEED_LOST_FAILURES: u32 = 3;

/// How long a *successfully subscribed* device may say nothing before the
/// operator is told about it.
///
/// This is a diagnostic, not a gate input. Silence is genuinely ambiguous —
/// a still scene and a camera whose motion rule was never enabled look
/// identical from here — so it must never move the gate: inferring "broken"
/// from silence would force continuous recording on exactly the quiet
/// scenes gating exists to skip. The gate is already safe across this window
/// because [`GateState::ever_delivered`] holds it open until a first verdict
/// arrives; what was missing is any way for an operator to find out why a
/// camera is recording continuously.
const SILENCE_WARN_AFTER: Duration = Duration::from_secs(180);

/// Where the driver delivers what it pulls. Implemented by
/// [`OnvifMotionGate`] for the gate shape, and by the composition root for
/// the trigger shape ([server/wiring.md]).
pub trait OnvifMotionSink: Send + Sync + 'static {
    /// The device reported motion starting (`true`) or ending (`false`),
    /// delivered to Falcon at `at`.
    ///
    /// `at` is Falcon's own arrival stamp, on the clock that stamps each
    /// frame's `MediaFrame::received_at` at ingest, never the device's
    /// `UtcTime`: surveillance hardware routinely runs with a skewed or
    /// absent RTC, and a gate compares this against frame arrival times.
    fn motion(&self, active: bool, at: Timestamp);

    /// The event feed is not delivering and is not expected to shortly.
    /// Consumers that gate on it must fail open.
    fn feed_lost(&self);

    /// The event feed is delivering again.
    fn feed_restored(&self);
}

#[derive(Debug)]
struct GateState {
    /// The device's motion as windows of frame arrival time: each runs from
    /// a start edge's arrival to its stop edge's plus the cooldown, so a
    /// subject that pauses does not chop the recording into fragments.
    /// Keyed on arrival rather than on the instant a frame is decided, so a
    /// recorder lagging ingest still records exactly what arrived during
    /// the motion (#110).
    windows: ArrivalWindows,
    /// When the open motion started on the monotonic clock: how long it
    /// lasted is what places it on a wall clock that stepped while it was
    /// live.
    opened: Option<Instant>,
    /// The feed is gone; record unconditionally until it returns.
    fail_open: bool,
    /// Whether this gate has ever had a verdict from the device.
    ///
    /// An established subscription proves the Events *service* answered, not
    /// that the device's motion *rule* is enabled — a camera in its factory
    /// state subscribes cleanly and then publishes nothing, forever. Closing
    /// the gate on subscription alone therefore silently records nothing at
    /// all, so [`OnvifMotionSink::feed_restored`] may only lift the initial
    /// fail-open once this is set, which happens on the first delivered
    /// notification and never again.
    ever_delivered: bool,
}

/// A [`MotionGate`] whose verdict is the camera's own motion detector.
///
/// Used only where no decoding gate can run. It decodes nothing — `decide`
/// looks the frame's arrival up in a short, bounded list of motion windows,
/// so it costs the recorder nothing on the hot path.
#[derive(Debug)]
pub struct OnvifMotionGate {
    camera: String,
    cooldown: Duration,
    /// The clock that stamps frame arrivals and motion edges, read to see
    /// it step while motion is live.
    wall_clock: fn() -> Timestamp,
    state: Mutex<GateState>,
}

impl OnvifMotionGate {
    /// A gate that records while the device reports motion and for
    /// `cooldown` after it stops.
    #[must_use]
    pub fn new(camera_id: CameraId, cooldown: Duration) -> Self {
        Self {
            camera: camera_id.to_string(),
            cooldown,
            wall_clock: Timestamp::now,
            state: Mutex::new(GateState {
                windows: ArrivalWindows::default(),
                opened: None,
                // Until the first notification arrives the gate has no
                // information, and "no information" must mean "record" —
                // starting up closed would silently drop footage during
                // subscription setup.
                fail_open: true,
                ever_delivered: false,
            }),
        }
    }
}

impl OnvifMotionSink for OnvifMotionGate {
    fn motion(&self, active: bool, at: Timestamp) {
        let mut state = self.state.lock();
        if active {
            state.opened.get_or_insert_with(Instant::now);
            state.windows.open(at);
        } else {
            let lasted = state
                .opened
                .take()
                .map_or(Duration::ZERO, |opened| opened.elapsed());
            state.windows.close(at, after(at, self.cooldown), lasted);
        }
        // The first delivered verdict is what proves the device's motion
        // rule is live, and it is the only thing that may close the initial
        // fail-open. A subscription answering is not evidence of a detector.
        let first = !state.ever_delivered;
        state.ever_delivered = true;
        if first {
            state.fail_open = false;
        }
        drop(state);
        if first {
            info!(
                camera = %self.camera,
                "first ONVIF motion notification received; gating on the device's detector"
            );
        }
        counter!(
            "falcon_onvif_motion_events_total",
            "camera" => self.camera.clone(),
            "state" => if active { "start" } else { "end" },
        )
        .increment(1);
    }

    fn feed_lost(&self) {
        let mut state = self.state.lock();
        if state.fail_open {
            return;
        }
        state.fail_open = true;
        drop(state);
        counter!("falcon_motion_gate_fail_open_total",
            "camera" => self.camera.clone(), "reason" => "onvif_feed_lost")
        .increment(1);
        warn!(
            camera = %self.camera,
            "MOTION GATE FAIL-OPEN: the ONVIF event subscription this camera gates on is not \
             delivering, so the gate can never receive a verdict. Recording continuously until \
             it returns (stream/recording.md D11). Remedy: check the camera's event service and \
             `cameras.*.onvif_url`, or use motion mode with a decodable codec to gate \
             on Falcon's own analysis instead"
        );
    }

    fn feed_restored(&self) {
        let mut state = self.state.lock();
        if !state.fail_open {
            return;
        }
        // A subscription that answers proves the Events service is reachable
        // — nothing more. Until this camera has delivered at least one
        // notification the gate still has no verdict to gate on, so lifting
        // the fail-open here would close the gate on a device that may never
        // speak, and record nothing at all until someone noticed the missing
        // footage.
        if !state.ever_delivered {
            drop(state);
            debug!(
                camera = %self.camera,
                "ONVIF subscription established but no notification yet; still recording \
                 unconditionally"
            );
            return;
        }
        // Deliberately recoverable, unlike D11's latch. That latch covers a
        // permanent condition decided once at startup — a codec this backend
        // will never decode. A subscription is transient by nature: a camera
        // reboot or a switch blip must not disable gating for the process
        // lifetime.
        state.fail_open = false;
        drop(state);
        info!(camera = %self.camera, "ONVIF event subscription restored; motion gating resumed");
    }
}

#[async_trait]
impl MotionGate for OnvifMotionGate {
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        let mut state = self.state.lock();
        // Fail-open is the feed's state now, not a window: while the gate
        // has no verdict to gate on, every frame records whenever it
        // arrived. The windows are still consulted so their pruning horizon
        // keeps pace with the recorder.
        if let Some(opened) = state.opened {
            // A wall clock that stepped back while the motion is live moves
            // where the frames arriving now are stamped.
            state.windows.observe((self.wall_clock)(), opened.elapsed());
        }
        let in_window = state.windows.contains(frame.received_at);
        let recording = state.fail_open || in_window;
        Ok(if recording {
            MotionDecision::Record
        } else {
            MotionDecision::Skip
        })
    }

    fn name(&self) -> &'static str {
        "onvif_motion"
    }
}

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

/// A gate that prefers Falcon's own visual analysis and falls back to the
/// camera's detector once that analysis is known blind.
///
/// This is the case [stream/recording.md] D11's fail-open latch exists for,
/// improved rather than replaced: when `LumaDeltaGate` latches — the codec
/// is undecodable on the selected backend, or verdicts never arrive — it
/// records unconditionally because it has no other information. With a
/// pull-point subscription there *is* other information, so an H.265 camera
/// on a CPU-only host stops recording 24/7 and starts gating on what the
/// device reports.
///
/// The latch is still taken, once and loudly, by the inner gate: the
/// operator is told analysis is unavailable even though the outcome is no
/// longer "record everything". Codec support is only knowable after connect
/// (D11), which is why this is a runtime handover rather than a wiring-time
/// choice between two gates.
#[derive(Debug)]
pub struct OnvifBackedGate {
    luma: Arc<super::LumaDeltaGate>,
    onvif: Arc<OnvifMotionGate>,
}

impl OnvifBackedGate {
    /// Pair a visual gate with the device-backed one that covers for it.
    #[must_use]
    pub fn new(luma: Arc<super::LumaDeltaGate>, onvif: Arc<OnvifMotionGate>) -> Self {
        Self { luma, onvif }
    }
}

#[async_trait]
impl MotionGate for OnvifBackedGate {
    async fn decide(&self, frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        // The inner gate runs first even when it is expected to be blind:
        // its `decide` is what detects and latches the unsupported codec,
        // and skipping it would lose the operator-facing warning.
        let visual = self.luma.decide(frame).await?;
        if self.luma.analysis_unavailable() {
            return self.onvif.decide(frame).await;
        }
        Ok(visual)
    }

    fn take_late_motion(&self) -> Option<std::time::Duration> {
        self.luma.take_late_motion()
    }

    fn name(&self) -> &'static str {
        "onvif_backed_luma"
    }
}

/// Fans one subscription's notifications out to several sinks.
///
/// Used where the events feed does two jobs at once: forcing the visual gate
/// open while it works, and driving [`OnvifMotionGate`] for the moment it
/// stops working.
pub struct OnvifMotionFanout {
    sinks: Vec<Arc<dyn OnvifMotionSink>>,
}

impl std::fmt::Debug for OnvifMotionFanout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnvifMotionFanout")
            .field("sinks", &self.sinks.len())
            .finish()
    }
}

impl OnvifMotionFanout {
    /// Deliver to every sink, in order.
    #[must_use]
    pub fn new(sinks: Vec<Arc<dyn OnvifMotionSink>>) -> Self {
        Self { sinks }
    }
}

impl OnvifMotionSink for OnvifMotionFanout {
    fn motion(&self, active: bool, at: Timestamp) {
        for sink in &self.sinks {
            sink.motion(active, at);
        }
    }
    fn feed_lost(&self) {
        for sink in &self.sinks {
            sink.feed_lost();
        }
    }
    fn feed_restored(&self) {
        for sink in &self.sinks {
            sink.feed_restored();
        }
    }
}

enum SessionOutcome {
    Cancelled,
    Failed(OnvifError),
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use bytes::Bytes;
    use jiff::SignedDuration;
    use url::Url;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use falcon_media::{FrameKind, VideoCodec};

    use super::*;

    fn frame() -> MediaFrame {
        MediaFrame {
            payload: Bytes::from_static(b"\x00\x00\x00\x01"),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::ZERO,
            dts: Duration::ZERO,
            is_keyframe: true,
            received_at: Timestamp::now(),
        }
    }

    async fn verdict(gate: &OnvifMotionGate) -> MotionDecision {
        gate.decide(&frame()).await.unwrap()
    }

    /// Before the first notification the gate knows nothing, and "nothing"
    /// must mean record — a gate that started closed would silently drop
    /// footage for the whole subscription-setup window.
    #[test]
    fn the_retry_delay_doubles_from_the_floor_and_returns_to_it() {
        assert_eq!(retry_delay(1), RETRY_INITIAL);
        assert_eq!(retry_delay(2), RETRY_INITIAL * 2);
        assert_eq!(retry_delay(3), RETRY_INITIAL * 4);
        assert_eq!(retry_delay(30), RETRY_MAX, "the schedule is capped");
        // `run` only asks after an increment, so zero is unreachable there;
        // it is pinned anyway so the floor is total. The point of deriving
        // the delay from the count at all is that a camera whose feed came
        // back is reset to zero, so its next blip waits a second rather than
        // the minute its last outage escalated to.
        assert_eq!(retry_delay(0), RETRY_INITIAL);
    }

    /// Surveillance hardware routinely runs with no working RTC. A camera
    /// whose clock is an hour behind stamps a termination time in our past,
    /// and reading that against *our* clock says "already expired" — which
    /// collapses the term to its floor and renews at 1 Hz for the process
    /// lifetime, defeating the long poll the subscription exists for.
    /// WS-BaseNotification sends `CurrentTime` so the grant can be measured
    /// on the clock that stamped it.
    #[test]
    fn a_skewed_device_clock_does_not_collapse_the_term() {
        let granted_for = |skew: SignedDuration, term_secs: i64| {
            let device_now = Timestamp::now() + skew;
            effective_term(
                SUBSCRIPTION_TERMINATION,
                SubscriptionTerm {
                    termination_time: Some(device_now + jiff::SignedDuration::from_secs(term_secs)),
                    current_time: Some(device_now),
                },
            )
        };
        for skew in [
            jiff::SignedDuration::from_hours(-1),
            jiff::SignedDuration::ZERO,
            jiff::SignedDuration::from_hours(1),
        ] {
            assert_eq!(
                granted_for(skew, 30),
                Duration::from_secs(30),
                "a device {skew} off still granted thirty seconds",
            );
        }
        // A device that sends no clock of its own is still measured against
        // ours, and one that names no termination keeps our cadence.
        assert_eq!(
            effective_term(SUBSCRIPTION_TERMINATION, SubscriptionTerm::default()),
            SUBSCRIPTION_TERMINATION,
        );
        // A termination time in our past with no device clock to measure it
        // against is unreadable, not a grant of zero: the likeliest cause is
        // the very skew this test is about. Keeping our own cadence is the
        // conservative reading — the alternative renews at the floor forever
        // on exactly the hardware that cannot tell us it is fine.
        assert_eq!(
            effective_term(
                SUBSCRIPTION_TERMINATION,
                SubscriptionTerm {
                    termination_time: Some(Timestamp::now() - jiff::SignedDuration::from_hours(1)),
                    current_time: None,
                },
            ),
            SUBSCRIPTION_TERMINATION,
        );
        // A grant that is readable but tiny is floored rather than allowed to
        // spin.
        assert_eq!(
            effective_term(
                SUBSCRIPTION_TERMINATION,
                SubscriptionTerm {
                    termination_time: Some(
                        Timestamp::now() + jiff::SignedDuration::from_millis(50)
                    ),
                    current_time: None,
                },
            ),
            MIN_SUBSCRIPTION_TERM,
        );
    }

    /// A device is free to grant a shorter subscription than we asked for,
    /// and 10 s is a common firmware minimum. The renewal lead is subtracted
    /// from the term, so a term at or under the margin collapses the lead to
    /// nothing: renewal is then due the instant the subscription opens, which
    /// is either a spin or — once the term has elapsed — too late.
    #[test]
    fn a_short_grant_still_leaves_time_to_renew() {
        for secs in [2u64, 5, 10, 20] {
            let term = Duration::from_secs(secs);
            let lead = renew_after(term);
            assert!(
                lead > Duration::ZERO,
                "a {secs}s subscription must be renewed before it expires, not at expiry",
            );
            assert!(
                lead < term,
                "a {secs}s subscription must be renewed inside its own term",
            );
        }
        // The long case is unchanged: 60 s asked, renewed at 40 s.
        assert_eq!(
            renew_after(SUBSCRIPTION_TERMINATION),
            Duration::from_secs(40)
        );
    }

    /// Wait until the device has been sent a request whose body contains
    /// `needle`, or give up.
    async fn wait_for_request(server: &MockServer, needle: &str, within: Duration) -> bool {
        tokio::time::timeout(within, async {
            loop {
                let seen = server
                    .received_requests()
                    .await
                    .unwrap_or_default()
                    .iter()
                    .any(|req| String::from_utf8_lossy(&req.body).contains(needle));
                if seen {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .is_ok()
    }

    fn create_body_granting(uri: &str, term: Duration) -> String {
        let until = (Timestamp::now() + SignedDuration::try_from(term).unwrap()).to_string();
        format!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
  <tev:CreatePullPointSubscriptionResponse xmlns:tev="http://www.onvif.org/ver10/events/wsdl"
      xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2">
   <tev:SubscriptionReference>
    <wsa:Address xmlns:wsa="http://www.w3.org/2005/08/addressing">{uri}/onvif/Subscription</wsa:Address>
   </tev:SubscriptionReference>
   <wsnt:TerminationTime>{until}</wsnt:TerminationTime>
  </tev:CreatePullPointSubscriptionResponse></s:Body></s:Envelope>"#
        )
    }

    fn renew_body_granting(term: Duration) -> String {
        let now = Timestamp::now();
        let until = (now + SignedDuration::try_from(term).unwrap()).to_string();
        let now = now.to_string();
        format!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
  <wsnt:RenewResponse xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2">
   <wsnt:TerminationTime>{until}</wsnt:TerminationTime>
   <wsnt:CurrentTime>{now}</wsnt:CurrentTime>
  </wsnt:RenewResponse></s:Body></s:Envelope>"#
        )
    }

    const EMPTY_PULL_BODY: &str = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
  <tev:PullMessagesResponse xmlns:tev="http://www.onvif.org/ver10/events/wsdl"/>
  </s:Body></s:Envelope>"#;

    /// The device's granted `TerminationTime` is parsed and its field is
    /// documented as driving renewal scheduling. A device that grants three
    /// seconds must therefore be renewed inside three seconds — not on this
    /// module's own 40 s cadence, which lets the subscription lapse and every
    /// later poll fault against a subscription the device has forgotten.
    #[tokio::test]
    async fn a_device_granted_term_drives_renewal() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("CreatePullPointSubscription"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                create_body_granting(&server.uri(), Duration::from_secs(3)),
                "application/soap+xml",
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("PullMessages"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(EMPTY_PULL_BODY, "application/soap+xml"),
            )
            .mount(&server)
            .await;

        let sink = Arc::new(RecordingSink::default());
        let client =
            OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
        let source = OnvifMotionSource::new(CameraId::new(), client, sink.clone());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(source.run(cancel.clone()));

        let renewed = wait_for_request(&server, "Renew", Duration::from_secs(6)).await;
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        assert!(
            renewed,
            "a subscription the device granted for 3s was never renewed inside it",
        );
    }

    /// A device may hand out a generous subscription and then cap every
    /// renewal at its firmware minimum. Scheduling from the create's grant
    /// forever lets the subscription lapse exactly as ignoring the grant
    /// did — the renewal's own `TerminationTime` is what is in force after
    /// the first renewal.
    #[tokio::test]
    async fn a_renewal_reschedules_from_what_it_granted() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("CreatePullPointSubscription"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                create_body_granting(&server.uri(), Duration::from_secs(10)),
                "application/soap+xml",
            ))
            .mount(&server)
            .await;
        // Every renewal is capped at two seconds, so the next one is due one
        // second later — not five, which is what the create implied.
        Mock::given(method("POST"))
            .and(body_string_contains("Renew"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                renew_body_granting(Duration::from_secs(2)),
                "application/soap+xml",
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("PullMessages"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(EMPTY_PULL_BODY, "application/soap+xml"),
            )
            .mount(&server)
            .await;

        let sink = Arc::new(RecordingSink::default());
        let client =
            OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
        let source = OnvifMotionSource::new(CameraId::new(), client, sink.clone());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(source.run(cancel.clone()));

        tokio::time::sleep(Duration::from_secs(8)).await;
        let renewals = server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .filter(|req| String::from_utf8_lossy(&req.body).contains("Renew"))
            .count();
        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
        assert!(
            renewals >= 3,
            "a device capping renewals at 2s was renewed {renewals} time(s) in 8s; \
             scheduling still follows the 10s the create granted",
        );
    }

    #[tokio::test]
    async fn a_fresh_gate_records_until_the_feed_speaks() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(5));
        assert_eq!(verdict(&gate).await, MotionDecision::Record);
    }

    /// H1: an established subscription proves the Events *service* answered,
    /// never that the device's motion *rule* is enabled. A camera in its
    /// factory state subscribes cleanly and then publishes nothing forever;
    /// closing the gate on subscription alone recorded absolutely nothing,
    /// silently and indefinitely, on exactly the H.265-on-CPU camera this
    /// feature exists to improve.
    #[tokio::test]
    async fn a_subscribed_but_silent_device_keeps_recording() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(5));
        gate.feed_restored();
        assert_eq!(
            verdict(&gate).await,
            MotionDecision::Record,
            "a subscription that has delivered nothing must not close the gate"
        );
        // Still nothing after a second successful re-subscription.
        gate.feed_lost();
        gate.feed_restored();
        assert_eq!(verdict(&gate).await, MotionDecision::Record);
    }

    /// ...and the first real verdict is what hands control to the device.
    #[tokio::test]
    async fn the_first_notification_is_what_closes_the_gate() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(5));
        let t0 = Timestamp::now();
        gate.feed_restored();
        assert_eq!(verdict_for(&gate, t0).await, MotionDecision::Record);
        gate.motion(true, t0);
        gate.motion(false, t0);
        assert_eq!(
            verdict_for(&gate, t0 + secs(6)).await,
            MotionDecision::Skip,
            "once the device has spoken, a quiet scene must gate closed"
        );
    }

    #[tokio::test]
    async fn motion_start_records_and_stop_releases_after_the_cooldown() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(5));
        let t0 = Timestamp::now();
        gate.feed_restored();
        gate.motion(false, t0);
        assert_eq!(
            verdict_for(&gate, t0).await,
            MotionDecision::Record,
            "the stop edge still opens the cooldown window"
        );
        assert_eq!(verdict_for(&gate, t0 + secs(6)).await, MotionDecision::Skip);

        let start = t0 + secs(10);
        gate.motion(true, start);
        assert_eq!(verdict_for(&gate, start).await, MotionDecision::Record);
        assert_eq!(
            verdict_for(&gate, start + secs(600)).await,
            MotionDecision::Record,
            "an unclosed motion event keeps recording; only a stop edge starts the cooldown"
        );

        let stop = start + secs(601);
        gate.motion(false, stop);
        assert_eq!(
            verdict_for(&gate, stop + secs(4)).await,
            MotionDecision::Record,
            "still cooling"
        );
        assert_eq!(
            verdict_for(&gate, stop + secs(6)).await,
            MotionDecision::Skip
        );
    }

    /// A gate whose only sensor has gone away must record, not hold `Skip`
    /// forever — the same principle as the decode-starvation latch
    /// ([stream/recording] D11).
    #[tokio::test]
    async fn a_lost_feed_fails_open_and_a_restored_one_resumes_gating() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(1));
        let t0 = Timestamp::now();
        gate.feed_restored();
        gate.motion(false, t0);
        assert_eq!(verdict_for(&gate, t0 + secs(2)).await, MotionDecision::Skip);

        gate.feed_lost();
        assert_eq!(
            verdict_for(&gate, t0 + secs(3)).await,
            MotionDecision::Record
        );

        // Unlike D11's permanent latch, this one recovers: a camera reboot
        // must not disable gating for the process lifetime.
        gate.feed_restored();
        assert_eq!(verdict_for(&gate, t0 + secs(4)).await, MotionDecision::Skip);
    }

    /// The windows a recorder has yet to reach are bounded: a device
    /// flapping far faster than the recorder decides cannot grow the gate
    /// without limit, and the bound fails toward recording.
    #[tokio::test]
    async fn a_flapping_device_keeps_a_bounded_history_that_still_records() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(1));
        let t0 = Timestamp::now();
        let bursts = i64::try_from(super::super::windows::MAX_WINDOWS).unwrap() * 4;
        for burst in 0..bursts {
            gate.motion(true, t0 + secs(burst * 10));
            gate.motion(false, t0 + secs(burst * 10 + 1));
        }
        assert!(
            gate.state.lock().windows.len() <= super::super::windows::MAX_WINDOWS,
            "the history is capped"
        );
        for burst in 0..bursts {
            assert_eq!(
                verdict_for(&gate, t0 + secs(burst * 10)).await,
                MotionDecision::Record,
                "burst {burst} still records once the recorder reaches it"
            );
        }
        // Only the bursts within the prune slack of the newest frame decided
        // remain: starts at newest, newest - 10s, ..., newest - 60s.
        assert_eq!(
            gate.state.lock().windows.len(),
            7,
            "decided windows are pruned"
        );
    }

    /// A frame that reached ingest at `at`.
    fn frame_received(at: Timestamp) -> MediaFrame {
        MediaFrame {
            received_at: at,
            ..frame()
        }
    }

    async fn verdict_for(gate: &OnvifMotionGate, at: Timestamp) -> MotionDecision {
        gate.decide(&frame_received(at)).await.unwrap()
    }

    fn secs(s: i64) -> SignedDuration {
        SignedDuration::from_secs(s)
    }

    fn millis(ms: i64) -> SignedDuration {
        SignedDuration::from_millis(ms)
    }

    /// #110: a recorder `LAG` behind ingest decides each frame long after it
    /// arrived. The window it records must be the one the frame arrived in —
    /// motion plus cooldown — not the one in force when it is decided:
    /// otherwise the tail of real motion goes unmarked once the lag exceeds
    /// the cooldown, and frames from before the motion are marked while it
    /// is still live.
    #[tokio::test(start_paused = true)]
    async fn a_lagging_recorder_records_what_arrived_inside_motion_and_cooldown() {
        const COOLDOWN: Duration = Duration::from_secs(5);
        const LAG: Duration = Duration::from_secs(10);
        let gate = OnvifMotionGate::new(CameraId::new(), COOLDOWN);
        gate.feed_restored();
        let t0 = Timestamp::now();
        let t1 = t0 + secs(3);

        gate.motion(true, t0);
        assert_eq!(
            verdict_for(&gate, t0 - secs(1)).await,
            MotionDecision::Skip,
            "a frame that arrived before the motion started is not motion, even while it is live"
        );
        tokio::time::advance(Duration::from_secs(3)).await;
        gate.motion(false, t1);

        // The recorder reaches these frames only after the cooldown has long
        // since elapsed on the wall clock.
        tokio::time::advance(COOLDOWN + LAG).await;
        let end = t1 + SignedDuration::try_from(COOLDOWN).unwrap();
        let mut at = t0 - secs(1);
        while at <= end + secs(1) {
            let expected = if at >= t0 && at < end {
                MotionDecision::Record
            } else {
                MotionDecision::Skip
            };
            assert_eq!(
                verdict_for(&gate, at).await,
                expected,
                "a frame that arrived {} after the motion started",
                at.duration_since(t0),
            );
            at += millis(250);
        }
    }

    /// Motion opens at wall-clock `T`, and while it is live the wall clock
    /// steps back by more than the motion so far plus the cooldown, so the
    /// stop edge is stamped before `T`. A recorder lagging behind all of it
    /// must still record the motion before the step, the motion after it,
    /// and the cooldown — as the monotonic deadlines before #110 did.
    #[tokio::test(start_paused = true)]
    async fn a_backward_step_inside_motion_keeps_it_for_a_lagging_recorder() {
        const COOLDOWN: Duration = Duration::from_secs(5);
        let gate = OnvifMotionGate::new(CameraId::new(), COOLDOWN);
        gate.feed_restored();
        let t = Timestamp::now();
        let step = secs(600);

        gate.motion(true, t);
        // Live for 4 s, then the clock steps back; live 3 s more on it.
        tokio::time::advance(Duration::from_secs(7)).await;
        let landed = t + secs(4) - step;
        let stop = landed + secs(3);
        gate.motion(false, stop);
        tokio::time::advance(Duration::from_secs(60)).await;

        let end = stop + SignedDuration::try_from(COOLDOWN).unwrap();
        let mut frames = Vec::new();
        let mut at = t;
        while at < t + secs(4) {
            frames.push(("the backlog before the step", at));
            at += millis(250);
        }
        let mut at = landed;
        while at < end {
            let what = if at < stop {
                "motion after the step"
            } else {
                "the cooldown"
            };
            frames.push((what, at));
            at += millis(250);
        }
        for (what, at) in frames {
            assert_eq!(
                verdict_for(&gate, at).await,
                MotionDecision::Record,
                "{what}: a frame that arrived at {at}"
            );
        }
        assert_eq!(
            verdict_for(&gate, end + secs(1)).await,
            MotionDecision::Skip,
            "the cooldown still ends"
        );
    }

    /// A wall clock that follows tokio's paused one from where it started on
    /// this test's thread, and steps when told to.
    mod stepped_clock {
        use std::cell::Cell;

        use jiff::{SignedDuration, Timestamp};
        use tokio::time::Instant;

        thread_local! {
            static ORIGIN: (Timestamp, Instant) = (Timestamp::now(), Instant::now());
            static STEPPED: Cell<SignedDuration> = const { Cell::new(SignedDuration::ZERO) };
        }

        pub(super) fn now() -> Timestamp {
            let (wall, mono) = ORIGIN.with(|origin| *origin);
            let ran = SignedDuration::try_from(mono.elapsed()).unwrap();
            wall + ran + STEPPED.with(Cell::get)
        }

        pub(super) fn step(by: SignedDuration) {
            STEPPED.with(|stepped| stepped.set(stepped.get() + by));
        }
    }

    /// The same step with a recorder that keeps up: it decides the frames
    /// after the step while the motion is still open, and they record.
    #[tokio::test(start_paused = true)]
    async fn a_backward_step_inside_motion_keeps_recording_live_frames() {
        const COOLDOWN: Duration = Duration::from_secs(5);
        let mut gate = OnvifMotionGate::new(CameraId::new(), COOLDOWN);
        gate.wall_clock = stepped_clock::now;
        gate.feed_restored();
        let t = stepped_clock::now();
        let step = secs(600);

        gate.motion(true, t);
        for s in 0..4 {
            assert_eq!(
                verdict_for(&gate, t + secs(s)).await,
                MotionDecision::Record
            );
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        stepped_clock::step(-step);
        let landed = t + secs(4) - step;
        assert_eq!(stepped_clock::now(), landed);
        for s in 0..3 {
            assert_eq!(
                verdict_for(&gate, landed + secs(s)).await,
                MotionDecision::Record,
                "a frame {s}s after the step, motion still live"
            );
            tokio::time::advance(Duration::from_secs(1)).await;
        }
        let stop = landed + secs(3);
        gate.motion(false, stop);
        for s in 0..5 {
            assert_eq!(
                verdict_for(&gate, stop + secs(s)).await,
                MotionDecision::Record,
                "a frame {s}s into the cooldown"
            );
        }
        assert_eq!(
            verdict_for(&gate, stop + secs(5)).await,
            MotionDecision::Skip,
            "the cooldown still ends"
        );
    }

    /// Two bursts the lagging recorder has not reached yet each keep their
    /// own window; the still gap between them is not recorded, and a later
    /// burst does not erase an earlier one.
    #[tokio::test(start_paused = true)]
    async fn a_lagging_recorder_keeps_each_burst_and_skips_the_gap() {
        const COOLDOWN: Duration = Duration::from_secs(5);
        let gate = OnvifMotionGate::new(CameraId::new(), COOLDOWN);
        gate.feed_restored();
        let t0 = Timestamp::now();
        for (start, stop) in [(0, 2), (20, 22)] {
            gate.motion(true, t0 + secs(start));
            gate.motion(false, t0 + secs(stop));
        }
        tokio::time::advance(Duration::from_secs(60)).await;

        for at in -1..30 {
            let in_burst = (0..7).contains(&at) || (20..27).contains(&at);
            let expected = if in_burst {
                MotionDecision::Record
            } else {
                MotionDecision::Skip
            };
            assert_eq!(
                verdict_for(&gate, t0 + secs(at)).await,
                expected,
                "a frame that arrived {at}s after the first burst started"
            );
        }
    }

    /// Fail-open is a statement about the feed now, not about when a frame
    /// arrived: while the gate is starting up or its feed is lost, every
    /// frame records whatever its arrival time, and a restored feed gates
    /// on the device's edges again.
    #[tokio::test(start_paused = true)]
    async fn fail_open_records_every_arrival_time_and_recovers_to_edges() {
        const COOLDOWN: Duration = Duration::from_secs(1);
        let gate = OnvifMotionGate::new(CameraId::new(), COOLDOWN);
        let t0 = Timestamp::now();
        gate.feed_restored();
        assert_eq!(
            verdict_for(&gate, t0 - secs(60)).await,
            MotionDecision::Record,
            "a subscription that has delivered nothing must not close the gate"
        );

        gate.motion(false, t0);
        tokio::time::advance(Duration::from_secs(10)).await;
        assert_eq!(verdict_for(&gate, t0 + secs(5)).await, MotionDecision::Skip);

        gate.feed_lost();
        for at in [-60, 0, 5, 60] {
            assert_eq!(
                verdict_for(&gate, t0 + secs(at)).await,
                MotionDecision::Record,
                "a lost feed records a frame that arrived at {at}s"
            );
        }

        gate.feed_restored();
        assert_eq!(
            verdict_for(&gate, t0 + millis(500)).await,
            MotionDecision::Record,
            "inside the cooldown of the stop edge"
        );
        assert_eq!(verdict_for(&gate, t0 + secs(5)).await, MotionDecision::Skip);
    }

    #[derive(Debug, Default)]
    struct RecordingSink {
        starts: AtomicU32,
        ends: AtomicU32,
        lost: AtomicU32,
        restored: AtomicU32,
    }

    impl OnvifMotionSink for RecordingSink {
        fn motion(&self, active: bool, _at: Timestamp) {
            if active {
                self.starts.fetch_add(1, Ordering::SeqCst);
            } else {
                self.ends.fetch_add(1, Ordering::SeqCst);
            }
        }
        fn feed_lost(&self) {
            self.lost.fetch_add(1, Ordering::SeqCst);
        }
        fn feed_restored(&self) {
            self.restored.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn create_body(uri: &str) -> String {
        format!(
            r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
  <tev:CreatePullPointSubscriptionResponse xmlns:tev="http://www.onvif.org/ver10/events/wsdl">
   <tev:SubscriptionReference>
    <wsa:Address xmlns:wsa="http://www.w3.org/2005/08/addressing">{uri}/onvif/Subscription</wsa:Address>
   </tev:SubscriptionReference>
  </tev:CreatePullPointSubscriptionResponse></s:Body></s:Envelope>"#
        )
    }

    const PULL_BODY: &str = r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
  <tev:PullMessagesResponse xmlns:tev="http://www.onvif.org/ver10/events/wsdl"
      xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2" xmlns:tt="http://www.onvif.org/ver10/schema">
   <wsnt:NotificationMessage>
    <wsnt:Topic>tns1:RuleEngine/CellMotionDetector/Motion</wsnt:Topic>
    <wsnt:Message><tt:Message UtcTime="2026-09-01T10:00:05Z">
     <tt:Data><tt:SimpleItem Name="IsMotion" Value="true"/></tt:Data>
    </tt:Message></wsnt:Message>
   </wsnt:NotificationMessage>
  </tev:PullMessagesResponse></s:Body></s:Envelope>"#;

    async fn wait_for(counter: &AtomicU32, at_least: u32) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while counter.load(Ordering::SeqCst) < at_least {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("sink never observed the expected signal");
    }

    #[tokio::test]
    async fn the_driver_subscribes_delivers_and_unsubscribes_on_cancel() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("CreatePullPointSubscription"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(create_body(&server.uri()), "application/soap+xml"),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("PullMessages"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(PULL_BODY, "application/soap+xml"),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_string_contains("Unsubscribe"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope"><s:Body>
                   <wsnt:UnsubscribeResponse xmlns:wsnt="http://docs.oasis-open.org/wsn/b-2"/>
                   </s:Body></s:Envelope>"#,
                "application/soap+xml",
            ))
            .expect(1..)
            .mount(&server)
            .await;

        let sink = Arc::new(RecordingSink::default());
        let client =
            OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
        let source = OnvifMotionSource::new(CameraId::new(), client, sink.clone());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(source.run(cancel.clone()));

        wait_for(&sink.starts, 1).await;
        assert_eq!(sink.restored.load(Ordering::SeqCst), 1);
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("driver must stop on cancel")
            .unwrap();
        // The Unsubscribe mock's `expect(1..)` is verified on drop.
    }

    /// The failure that actually loses footage is not a device that never
    /// answers — that one never closes the gate. It is a device that
    /// subscribes, delivers once (closing the gate on its detector), and
    /// then starts faulting `PullMessages`: an expired subscription, an
    /// events service that implements Create but not Pull, an auth
    /// regression after a firmware update. The gate has a verdict, so it
    /// stops recording; if nothing re-opens it the camera is dark
    /// indefinitely and nothing says so.
    #[tokio::test]
    async fn a_device_that_subscribes_but_cannot_pull_fails_the_gate_open() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_string_contains("CreatePullPointSubscription"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(create_body(&server.uri()), "application/soap+xml"),
            )
            .mount(&server)
            .await;
        // Subscribing works every time; pulling never does.
        Mock::given(method("POST"))
            .and(body_string_contains("PullMessages"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let sink = Arc::new(RecordingSink::default());
        let client =
            OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
        let source = OnvifMotionSource::new(CameraId::new(), client, sink.clone());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(source.run(cancel.clone()));

        // A subscription that establishes is not evidence of a live feed, so
        // repeated pull failures must still reach `feed_lost` and re-open the
        // gate — otherwise the counter is reset by the very call that proves
        // nothing.
        wait_for(&sink.lost, 1).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("driver must stop on cancel")
            .unwrap();
    }

    /// A device that never answers must not fail the camera — it must latch
    /// the gate open and keep trying.
    #[tokio::test]
    async fn a_dead_event_service_latches_the_gate_open() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let sink = Arc::new(RecordingSink::default());
        let client =
            OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
        let source = OnvifMotionSource::new(CameraId::new(), client, sink.clone());
        let cancel = CancellationToken::new();
        let task = tokio::spawn(source.run(cancel.clone()));

        wait_for(&sink.lost, 1).await;
        assert_eq!(
            sink.lost.load(Ordering::SeqCst),
            1,
            "the feed is declared lost once, after FEED_LOST_FAILURES tries"
        );
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("driver must stop on cancel")
            .unwrap();
    }
}
