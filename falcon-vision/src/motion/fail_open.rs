//! Holding the gate open when the picture cannot be judged.

use std::time::Duration;

use falcon_media::{FrameKind, MediaFrame};
use metrics::counter;
use tracing::{debug, warn};

use super::{LumaDeltaGate, STARVATION_FAIL_OPEN_KEYFRAMES, windows};

impl LumaDeltaGate {
    /// Force the gate open for frames that arrive within `cooldown` of `at`
    /// ([stream/recording] "Audio-triggered force-open"): `decide` records
    /// every frame whose `received_at` falls in `[at, at + cooldown)`
    /// unconditionally, however late the recorder reaches it. A **one-way,
    /// non-blocking** override — this call can open the gate and do nothing
    /// else: it cannot close it, cannot block it, and cannot fail. A further
    /// call adds its own window, extending one it overlaps; it never shortens
    /// or erases one a lagging recorder has yet to reach. Outside every
    /// window the gate makes its normal visual decision with no state
    /// carried over — the luma analysis kept running throughout.
    pub fn force_open(&self, at: jiff::Timestamp, cooldown: Duration) {
        self.state
            .lock()
            .forced_open
            .add(at, windows::after(at, cooldown));
        debug!(camera = %self.camera, cooldown_ms = cooldown.as_millis(),
            "motion gate forced open by sound event");
    }

    /// Whether this gate has latched fail-open because analysis can never
    /// produce a verdict for the camera ([stream/recording] D11) — an
    /// undecodable codec on the selected backend, or verdict starvation.
    ///
    /// Public so a composite gate can hand the decision to a *different*
    /// sensor once this one is known blind, rather than accepting the
    /// fail-open's unconditional recording as final
    /// ([`crate::OnvifBackedGate`]).
    #[must_use]
    pub fn analysis_unavailable(&self) -> bool {
        self.state.lock().fail_open
    }

    /// Whether `frame` arrived inside an audio force-open window.
    pub(super) fn forced_open(&self, frame: &MediaFrame) -> bool {
        self.state.lock().forced_open.contains(frame.received_at)
    }

    /// Fail-open latch entry check ([stream/recording] D11), run first on
    /// every `decide`. Returns `true` — record unconditionally — when the
    /// latch is already set, or sets it now because `frame`'s codec is
    /// un-analyzable on the selected decode backend (the analysis feed can
    /// never produce a verdict for this camera). The latch transition is
    /// edge-triggered: exactly one WARN and one
    /// `falcon_motion_gate_fail_open_total` increment, never a per-frame
    /// storm.
    pub(super) fn check_fail_open(&self, frame: &MediaFrame) -> bool {
        let mut state = self.state.lock();
        if state.fail_open {
            return true;
        }
        let FrameKind::Video(codec) = frame.kind else {
            return false;
        };
        let Some(capability) = &self.analysis_capability else {
            return false;
        };
        if capability.supports(codec) {
            return false;
        }
        state.fail_open = true;
        counter!("falcon_motion_gate_fail_open_total",
            "camera" => self.camera.clone(), "reason" => "unsupported_codec")
        .increment(1);
        warn!(
            camera = %self.camera,
            codec = codec.as_str(),
            backend = %capability.backend,
            "MOTION GATE FAIL-OPEN: this camera's stream codec cannot be decoded by the \
             selected CV decode backend, so the motion gate can never receive an analysis \
             verdict. Motion gating disabled; recording continuously (fail-open, \
             stream/recording.md D11). Remedy: configure the camera's stream as H.264, the only \
             codec analysis decodes (adr/0013), or set the camera's recording mode to \
             continuous to make continuous recording explicit"
        );
        true
    }

    /// A video keyframe was decided before its analysis arrived. If **no**
    /// analysis verdict has ever arrived on this gate, count it toward the
    /// starvation half of the fail-open latch ([stream/recording] D11); at
    /// [`STARVATION_FAIL_OPEN_KEYFRAMES`] such keyframes the gate latches
    /// open — a starved gate must record, not hold `Idle` forever. A gate
    /// that has ever seen a verdict is lagging, not starved: the
    /// hold-last-verdict policy stands and nothing is counted.
    pub(super) fn note_unanalyzed_keyframe(&self) {
        let mut state = self.state.lock();
        if state.fail_open || state.last_analyzed_pts.is_some() {
            return;
        }
        state.starvation_timeouts += 1;
        if state.starvation_timeouts < STARVATION_FAIL_OPEN_KEYFRAMES {
            return;
        }
        state.fail_open = true;
        counter!("falcon_motion_gate_fail_open_total",
            "camera" => self.camera.clone(), "reason" => "starvation")
        .increment(1);
        warn!(
            camera = %self.camera,
            keyframe_timeouts = STARVATION_FAIL_OPEN_KEYFRAMES,
            "MOTION GATE FAIL-OPEN: no analysis verdict has ever arrived for this camera \
             (unsupported codec, decoder failure, or CV misconfiguration — see the \
             cv:camera health component and falcon-vision logs). Motion gating disabled; \
             recording continuously until this camera's chain restarts (fail-open beats \
             fail-silent for a surveillance recorder, stream/recording.md D11)"
        );
    }
}
