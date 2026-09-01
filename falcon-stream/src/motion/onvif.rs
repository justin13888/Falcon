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
//! - **As the gate.** Where no decoding gate can run — `motion_gating` is
//!   off, or the camera's codec is undecodable on the selected backend, the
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

use crate::frame::MediaFrame;
use crate::onvif::{MotionNotification, OnvifClient, OnvifError};
use crate::{MotionDecision, MotionGate, StreamError};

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

/// Consecutive subscription failures tolerated before the gate is declared
/// starved and latches open. One is a blip; three in a row spanning the
/// backoff schedule is a camera whose events are not coming back soon.
const FEED_LOST_FAILURES: u32 = 3;

/// Where the driver delivers what it pulls. Implemented by
/// [`OnvifMotionGate`] for the gate shape, and by the composition root for
/// the trigger shape ([server/wiring.md]).
pub trait OnvifMotionSink: Send + Sync + 'static {
    /// The device reported motion starting (`true`) or ending (`false`).
    fn motion(&self, active: bool);

    /// The event feed is not delivering and is not expected to shortly.
    /// Consumers that gate on it must fail open.
    fn feed_lost(&self);

    /// The event feed is delivering again.
    fn feed_restored(&self);
}

#[derive(Debug)]
struct GateState {
    /// The device's last reported edge.
    active: bool,
    /// Recording continues until here after motion ends, so a subject that
    /// pauses does not chop the recording into fragments.
    cooldown_until: Option<Instant>,
    /// The feed is gone; record unconditionally until it returns.
    fail_open: bool,
}

/// A [`MotionGate`] whose verdict is the camera's own motion detector.
///
/// Used only where no decoding gate can run. It holds no frame state and
/// decodes nothing — `decide` is a state read, so it costs the recorder
/// nothing on the hot path.
#[derive(Debug)]
pub struct OnvifMotionGate {
    camera: String,
    cooldown: Duration,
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
            state: Mutex::new(GateState {
                active: false,
                cooldown_until: None,
                // Until the first notification arrives the gate has no
                // information, and "no information" must mean "record" —
                // starting up closed would silently drop footage during
                // subscription setup.
                fail_open: true,
            }),
        }
    }
}

impl OnvifMotionSink for OnvifMotionGate {
    fn motion(&self, active: bool) {
        let mut state = self.state.lock();
        state.active = active;
        if active {
            state.cooldown_until = None;
        } else {
            state.cooldown_until = Some(Instant::now() + self.cooldown);
        }
        drop(state);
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
             `cameras.*.onvif_url`, or set `motion_gating = true` with a decodable codec to gate \
             on Falcon's own analysis instead"
        );
    }

    fn feed_restored(&self) {
        let mut state = self.state.lock();
        if !state.fail_open {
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
    async fn decide(&self, _frame: &MediaFrame) -> Result<MotionDecision, StreamError> {
        let state = self.state.lock();
        let recording = state.fail_open
            || state.active
            || state
                .cooldown_until
                .is_some_and(|until| Instant::now() < until);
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
/// than holding it until expiry.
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
        let mut backoff = RETRY_INITIAL;
        let mut consecutive_failures: u32 = 0;

        loop {
            if cancel.is_cancelled() {
                return;
            }
            match self.session(&cancel).await {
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
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(RETRY_MAX);
            if consecutive_failures == 0 {
                backoff = RETRY_INITIAL;
            }
        }
    }

    /// One subscription's whole life. Returns only when cancelled or when
    /// the subscription is unusable.
    async fn session(&self, cancel: &CancellationToken) -> SessionOutcome {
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
        self.sink.feed_restored();

        let mut renew_at = Instant::now() + SUBSCRIPTION_TERMINATION.saturating_sub(RENEW_MARGIN);
        let outcome = loop {
            if cancel.is_cancelled() {
                break SessionOutcome::Cancelled;
            }
            if Instant::now() >= renew_at
                && let Err(err) = self
                    .client
                    .renew_subscription(&subscription, SUBSCRIPTION_TERMINATION)
                    .await
            {
                break SessionOutcome::Failed(err);
            } else if Instant::now() >= renew_at {
                renew_at = Instant::now() + SUBSCRIPTION_TERMINATION.saturating_sub(RENEW_MARGIN);
            }

            let started = Instant::now();
            let pull = tokio::select! {
                () = cancel.cancelled() => break SessionOutcome::Cancelled,
                pull = client.pull_messages(&subscription, PULL_TIMEOUT, MESSAGE_LIMIT) => pull,
            };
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
                Ok(notifications) => self.deliver(&notifications),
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
            self.sink.motion(notification.active);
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
    fn motion(&self, active: bool) {
        for sink in &self.sinks {
            sink.motion(active);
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
    use chrono::Utc;
    use url::Url;
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::frame::{FrameKind, VideoCodec};

    use super::*;

    fn frame() -> MediaFrame {
        MediaFrame {
            payload: Bytes::from_static(b"\x00\x00\x00\x01"),
            kind: FrameKind::Video(VideoCodec::H264),
            pts: Duration::ZERO,
            dts: Duration::ZERO,
            is_keyframe: true,
            received_at: Utc::now(),
        }
    }

    async fn verdict(gate: &OnvifMotionGate) -> MotionDecision {
        gate.decide(&frame()).await.unwrap()
    }

    /// Before the first notification the gate knows nothing, and "nothing"
    /// must mean record — a gate that started closed would silently drop
    /// footage for the whole subscription-setup window.
    #[tokio::test]
    async fn a_fresh_gate_records_until_the_feed_speaks() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(5));
        assert_eq!(verdict(&gate).await, MotionDecision::Record);
    }

    #[tokio::test(start_paused = true)]
    async fn motion_start_records_and_stop_releases_after_the_cooldown() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(5));
        gate.feed_restored();
        gate.motion(false);
        assert_eq!(
            verdict(&gate).await,
            MotionDecision::Record,
            "the stop edge still opens the cooldown window"
        );
        tokio::time::advance(Duration::from_secs(6)).await;
        assert_eq!(verdict(&gate).await, MotionDecision::Skip);

        gate.motion(true);
        assert_eq!(verdict(&gate).await, MotionDecision::Record);
        tokio::time::advance(Duration::from_secs(600)).await;
        assert_eq!(
            verdict(&gate).await,
            MotionDecision::Record,
            "an unclosed motion event keeps recording; only a stop edge starts the cooldown"
        );

        gate.motion(false);
        tokio::time::advance(Duration::from_secs(4)).await;
        assert_eq!(
            verdict(&gate).await,
            MotionDecision::Record,
            "still cooling"
        );
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(verdict(&gate).await, MotionDecision::Skip);
    }

    /// A gate whose only sensor has gone away must record, not hold `Skip`
    /// forever — the same principle as the decode-starvation latch
    /// ([stream/recording] D11).
    #[tokio::test(start_paused = true)]
    async fn a_lost_feed_fails_open_and_a_restored_one_resumes_gating() {
        let gate = OnvifMotionGate::new(CameraId::new(), Duration::from_secs(1));
        gate.feed_restored();
        gate.motion(false);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(verdict(&gate).await, MotionDecision::Skip);

        gate.feed_lost();
        assert_eq!(verdict(&gate).await, MotionDecision::Record);

        // Unlike D11's permanent latch, this one recovers: a camera reboot
        // must not disable gating for the process lifetime.
        gate.feed_restored();
        assert_eq!(verdict(&gate).await, MotionDecision::Skip);
    }

    #[derive(Debug, Default)]
    struct RecordingSink {
        starts: AtomicU32,
        ends: AtomicU32,
        lost: AtomicU32,
        restored: AtomicU32,
    }

    impl OnvifMotionSink for RecordingSink {
        fn motion(&self, active: bool) {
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
