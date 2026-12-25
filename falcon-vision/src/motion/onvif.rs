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

mod fanout;
mod gate;
mod source;
mod timing;

use std::time::Duration;

use jiff::Timestamp;

pub use fanout::{OnvifBackedGate, OnvifMotionFanout};
pub use gate::OnvifMotionGate;
pub use source::OnvifMotionSource;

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
/// because [`GateState::ever_delivered`](gate::GateState::ever_delivered) holds it open until a first verdict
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests;
