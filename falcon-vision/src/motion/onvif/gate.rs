//! The gate a camera's own detector opens.

use std::time::Duration;

use async_trait::async_trait;
use falcon_core::CameraId;
use falcon_media::{MediaFrame, MotionDecision, MotionGate, StreamError};
use jiff::Timestamp;
use metrics::counter;
use parking_lot::Mutex;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::OnvifMotionSink;
use crate::motion::windows::{ArrivalWindows, after};

#[derive(Debug)]
pub(super) struct GateState {
    /// The device's motion as windows of frame arrival time: each runs from
    /// a start edge's arrival to its stop edge's plus the cooldown, so a
    /// subject that pauses does not chop the recording into fragments.
    /// Keyed on arrival rather than on the instant a frame is decided, so a
    /// recorder lagging ingest still records exactly what arrived during
    /// the motion (#110).
    pub(super) windows: ArrivalWindows,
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
    pub(super) wall_clock: fn() -> Timestamp,
    pub(super) state: Mutex<GateState>,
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
