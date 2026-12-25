use std::sync::atomic::{AtomicU32, Ordering};

use bytes::Bytes;
use jiff::SignedDuration;
use url::Url;
use wiremock::matchers::{body_string_contains, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

use falcon_media::{FrameKind, VideoCodec};

use super::timing::{
    MIN_SUBSCRIPTION_TERM, RETRY_INITIAL, RETRY_MAX, SUBSCRIPTION_TERMINATION, effective_term,
    renew_after, retry_delay,
};
use super::*;
use falcon_core::CameraId;
use falcon_ingest::{OnvifClient, SubscriptionTerm};
use falcon_media::MotionGate;
use falcon_media::{MediaFrame, MotionDecision};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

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
                termination_time: Some(Timestamp::now() + jiff::SignedDuration::from_millis(50)),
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
    let client = OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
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
    let client = OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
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
        .respond_with(ResponseTemplate::new(200).set_body_raw(PULL_BODY, "application/soap+xml"))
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
    let client = OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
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
    let client = OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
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
    let client = OnvifClient::new(Url::parse(&format!("{}/onvif/events", server.uri())).unwrap());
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
